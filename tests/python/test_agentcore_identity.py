"""AgentCore Identity through boto3 and AWS's own helper package, against a small sign-in provider."""
import json, os, subprocess, sys, time, urllib.error, urllib.parse, urllib.request

import pytest
from botocore.exceptions import ClientError
from conftest import client
from oauth import provider
from test_agentcore_memory import fails


@pytest.fixture(scope="module")
def web():
    with provider() as p:
        yield p


@pytest.fixture(scope="module")
def aws(launch, tmp_path_factory, web):
    url = launch(tmp_path_factory.mktemp("identity"))[1]
    a = type("Aws", (), {"url": url, "control": client("bedrock-agentcore-control", url), "data": client("bedrock-agentcore", url), "secrets": client("secretsmanager", url)})
    a.control.create_workload_identity(name="bot", allowedResourceOauth2ReturnUrls=["http://localhost:1/done"])
    oauth(a, web, "sso")
    return a


def oauth(aws, web, name, secret="s3cret", **kw):
    return aws.control.create_oauth2_credential_provider(name=name, credentialProviderVendor="CustomOauth2", oauth2ProviderConfigInput={"customOauth2ProviderConfig": {"oauthDiscovery": {"discoveryUrl": web.url + "/.well-known/openid-configuration"}, "clientId": "me", "clientSecret": secret, **kw}})


def wat(aws, **who):
    if "userId" in who:
        return aws.data.get_workload_access_token_for_user_id(workloadName="bot", **who)["workloadAccessToken"]
    if "userToken" in who:
        return aws.data.get_workload_access_token_for_jwt(workloadName="bot", **who)["workloadAccessToken"]
    return aws.data.get_workload_access_token(workloadName="bot")["workloadAccessToken"]


class Stay(urllib.request.HTTPRedirectHandler):
    """Follows a person's browser until it comes back to the app."""
    def redirect_request(self, req, fp, code, msg, headers, new):
        if new.startswith("http://localhost:1/"):
            raise StopIteration(new)
        return super().redirect_request(req, fp, code, msg, headers, new)


def browse(url):
    try:
        urllib.request.build_opener(Stay).open(url)
    except StopIteration as e:
        return dict(urllib.parse.parse_qsl(urllib.parse.urlparse(str(e.value)).query))


def test_workloads(aws):
    c = aws.control
    r = c.create_workload_identity(name="crew", tags={"k": "v"})
    assert r["workloadIdentityArn"].endswith("workload-identity-directory/default/workload-identity/crew")
    assert c.list_tags_for_resource(resourceArn=r["workloadIdentityArn"])["tags"] == {"k": "v"}
    fails("ConflictException", "already exists", c.create_workload_identity, name="crew")
    c.update_workload_identity(name="crew", allowedResourceOauth2ReturnUrls=["http://a/b"])
    assert c.get_workload_identity(name="crew")["allowedResourceOauth2ReturnUrls"] == ["http://a/b"]
    assert {"bot", "crew"} <= {w["name"] for w in c.list_workload_identities()["workloadIdentities"]}
    c.delete_workload_identity(name="crew")
    fails("ResourceNotFoundException", "crew", c.get_workload_identity, name="crew")
    fails("ResourceNotFoundException", "nobody", aws.data.get_workload_access_token, workloadName="nobody")


def test_api_keys(aws):
    c = aws.control
    r = c.create_api_key_credential_provider(name="maps", apiKey="k-123")
    get = lambda: aws.data.get_resource_api_key(workloadIdentityToken=wat(aws), resourceCredentialProviderName="maps")["apiKey"]
    assert get() == "k-123" and "k-123" not in json.dumps(c.get_api_key_credential_provider(name="maps"), default=str)
    kept = aws.secrets.get_secret_value(SecretId=r["apiKeySecretArn"]["secretArn"])
    assert "k-123" in kept["SecretString"] and kept["Name"].startswith("bedrock-agentcore-identity!default/apikey/maps")
    c.update_api_key_credential_provider(name="maps", apiKey="k-456")
    assert get() == "k-456"
    assert "maps" in [p["name"] for p in c.list_api_key_credential_providers()["credentialProviders"]]
    with pytest.raises(ClientError, match="UnauthorizedException"):
        aws.data.get_resource_api_key(workloadIdentityToken="made-up", resourceCredentialProviderName="maps")
    c.delete_api_key_credential_provider(name="maps")
    fails("ResourceNotFoundException", "maps", c.get_api_key_credential_provider, name="maps")
    # Deleting and making it again works, since its secret is gone too.
    c.create_api_key_credential_provider(name="maps", apiKey="k-789")
    assert get() == "k-789"


def test_known_vendors(aws):
    r = aws.control.create_oauth2_credential_provider(name="gh", credentialProviderVendor="GithubOauth2", oauth2ProviderConfigInput={"githubOauth2ProviderConfig": {"clientId": "a", "clientSecret": "b"}})
    assert r["callbackUrl"].startswith(aws.url.replace("127.0.0.1", "localhost") + "/identities/oauth2/callback/")
    assert r["oauth2ProviderConfigOutput"]["githubOauth2ProviderConfig"]["oauthDiscovery"]["authorizationServerMetadata"]["tokenEndpoint"] == "https://github.com/login/oauth/access_token"
    assert aws.control.get_oauth2_credential_provider(name="gh")["credentialProviderVendor"] == "GithubOauth2"


def test_tokens_for_the_agent_itself(aws, web):
    ask = lambda **kw: aws.data.get_resource_oauth2_token(workloadIdentityToken=wat(aws), resourceCredentialProviderName="sso", oauth2Flow="M2M", **{"scopes": ["read"], **kw})["accessToken"]
    one = ask()
    assert one.startswith("client_credentials") and ask() == one, "tokens are kept until they expire"
    assert ask(scopes=["write"]) != one and ask(forceAuthentication=True) != one
    assert web.seen[-1]["scope"] == "read"
    web.life["seconds"] = 1
    try:
        short = ask(scopes=["short"])
        time.sleep(1.1)
        assert ask(scopes=["short"]) != short
    finally:
        web.life["seconds"] = 3600
    oauth(aws, web, "wrong", secret="nope")
    fails("ValidationException", "invalid_client", aws.data.get_resource_oauth2_token, workloadIdentityToken=wat(aws), resourceCredentialProviderName="wrong", oauth2Flow="M2M", scopes=[])


def test_a_person_signs_in(aws, web):
    token = wat(aws, userId="ann")
    want = dict(workloadIdentityToken=token, resourceCredentialProviderName="sso", oauth2Flow="USER_FEDERATION", scopes=["mail"], resourceOauth2ReturnUrl="http://localhost:1/done", customState="mine")
    fails("ValidationException", "allowedResourceOauth2ReturnUrls", aws.data.get_resource_oauth2_token, **{**want, "resourceOauth2ReturnUrl": "http://evil/"})
    r = aws.data.get_resource_oauth2_token(**want)
    assert "accessToken" not in r and r["sessionUri"].startswith("urn:ietf:params:oauth:request_uri:")
    back = browse(r["authorizationUrl"])
    assert back == {"session_id": r["sessionUri"], "state": "mine"}
    # No token yet: the app must first say whose browser came back.
    assert "accessToken" not in aws.data.get_resource_oauth2_token(**want, sessionUri=r["sessionUri"])
    fails("AccessDeniedException", "another user", aws.data.complete_resource_token_auth, userIdentifier={"userId": "eve"}, sessionUri=r["sessionUri"])
    aws.data.complete_resource_token_auth(userIdentifier={"userId": "ann"}, sessionUri=r["sessionUri"])
    got = aws.data.get_resource_oauth2_token(**want, sessionUri=r["sessionUri"])["accessToken"]
    assert got.startswith("authorization_code") and aws.data.get_resource_oauth2_token(**want)["accessToken"] == got
    # Someone else has to sign in for themselves.
    assert "accessToken" not in aws.data.get_resource_oauth2_token(**{**want, "workloadIdentityToken": wat(aws, userId="eve")})
    with pytest.raises(urllib.error.HTTPError) as e:
        urllib.request.urlopen(f"{aws.url}/identities/oauth2/authorize?request_uri=unknown")
    assert e.value.code == 400


def test_refresh_and_refusal(aws, web):
    want = dict(workloadIdentityToken=wat(aws, userId="kim"), resourceCredentialProviderName="sso", oauth2Flow="USER_FEDERATION", scopes=["files"], resourceOauth2ReturnUrl="http://localhost:1/done")
    web.life["seconds"] = 1
    try:
        r = aws.data.get_resource_oauth2_token(**want)
        browse(r["authorizationUrl"])
        aws.data.complete_resource_token_auth(userIdentifier={"userId": "kim"}, sessionUri=r["sessionUri"])
    finally:
        web.life["seconds"] = 3600
    time.sleep(1.1)
    assert aws.data.get_resource_oauth2_token(**want)["accessToken"].startswith("refresh_token")
    r = aws.data.get_resource_oauth2_token(**{**want, "scopes": ["x"], "customParameters": {"deny": "1"}})
    with pytest.raises(urllib.error.HTTPError) as e:
        browse(r["authorizationUrl"])
    assert b"access_denied" in e.value.read()
    assert aws.data.get_resource_oauth2_token(**{**want, "scopes": ["x"]}, sessionUri=r["sessionUri"])["sessionStatus"] == "FAILED"


def test_on_behalf_of_a_person(aws, web):
    mine = web.token(sub="ann")
    ask = lambda name: aws.data.get_resource_oauth2_token(workloadIdentityToken=wat(aws, userToken=mine), resourceCredentialProviderName=name, oauth2Flow="ON_BEHALF_OF_TOKEN_EXCHANGE", scopes=["s"])["accessToken"]
    oauth(aws, web, "swap", onBehalfOfTokenExchangeConfig={"grantType": "TOKEN_EXCHANGE"})
    assert ask("swap").startswith("token-exchange") and web.seen[-1]["subject_token"] == mine
    oauth(aws, web, "grant", onBehalfOfTokenExchangeConfig={"grantType": "JWT_AUTHORIZATION_GRANT"})
    assert ask("grant").startswith("jwt-bearer") and web.seen[-1]["assertion"] == mine


HELPER = """
import asyncio, sys
from bedrock_agentcore.identity.auth import requires_access_token, requires_api_key
from bedrock_agentcore.runtime import BedrockAgentCoreContext
from bedrock_agentcore.services.identity import IdentityClient
c = IdentityClient("us-east-1")
c.create_api_key_credential_provider({"name": "helper", "apiKey": "hush"})
c.create_workload_identity(name="helper-bot")
BedrockAgentCoreContext.set_workload_access_token(c.get_workload_access_token("helper-bot")["workloadAccessToken"])
@requires_api_key(provider_name="helper")
def key(*, api_key): return api_key
@requires_access_token(provider_name="sso", scopes=["read"], auth_flow="M2M")
async def token(*, access_token): return access_token
print(key(), asyncio.run(token()))
"""


def test_aws_helper_package(aws):
    env = {**os.environ, "AWS_ACCESS_KEY_ID": "test", "AWS_SECRET_ACCESS_KEY": "test", "AWS_DEFAULT_REGION": "us-east-1", "AWS_REGION": "us-east-1", "AWS_ENDPOINT_URL": aws.url, "BEDROCK_AGENTCORE_DP_ENDPOINT": aws.url, "BEDROCK_AGENTCORE_CP_ENDPOINT": aws.url}
    r = subprocess.run([sys.executable, "-c", HELPER], env=env, capture_output=True, text=True, timeout=60)
    assert r.stdout.startswith("hush client_credentials"), r.stderr[-3000:]
