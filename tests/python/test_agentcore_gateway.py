"""AgentCore Gateway through boto3 and the official MCP client, with real functions and servers behind it."""
import asyncio, json, os, re, socket, subprocess, sys, time, urllib.error, urllib.request, uuid

import httpx2, pytest
from conftest import client
from mcp import Client, MCPError
from mcp.client.streamable_http import streamable_http_client
from oauth import provider
from test_agentcore_memory import fails, until
from test_lambda import pack

ROLE = "arn:aws:iam::000000000000:role/gateway"
docker = pytest.mark.skipif(subprocess.run(["docker", "info"], capture_output=True).returncode != 0, reason="needs Docker")
TOOL = {"name": "get_weather", "description": "Weather forecast of a city", "inputSchema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}
IAM = [{"credentialProviderType": "GATEWAY_IAM_ROLE"}]
CODE = """
def handler(event, context):
    if event.get("city") == "Atlantis": raise ValueError("no such city")
    return {"event": event, "custom": context.client_context.custom}
"""
INTERCEPT = """
import json
def handler(event, context):
    m = event["mcp"]; body = m["gatewayRequest"]["body"]
    if "gatewayResponse" in m:
        r = m["gatewayResponse"]["body"]
        if "tools" in r.get("result", {}): r["result"]["tools"] = [t for t in r["result"]["tools"] if "secret" not in t["name"]]
        return {"interceptorOutputVersion": "1.0", "mcp": {"transformedGatewayResponse": {"statusCode": 200, "body": r, "headers": {"X-Seen": "yes"}}}}
    args = (body.get("params") or {}).get("arguments") or {}
    if args.get("city") == "Nowhere":
        return {"interceptorOutputVersion": "1.0", "mcp": {"transformedGatewayResponse": {"statusCode": 200, "body": {"jsonrpc": "2.0", "id": body["id"], "error": {"code": -32000, "message": "not for you"}}}}}
    if "city" in args: body["params"]["arguments"]["city"] = args["city"].upper()
    return {"interceptorOutputVersion": "1.0", "mcp": {"transformedGatewayRequest": {"body": body, "headers": {"X-Who": m["gatewayRequest"]["headers"].get("x-caller", "nobody")}}}}
"""
SERVER = """
import sys
from mcp.server import MCPServer
s = MCPServer("shop")
@s.tool()
def price(item: str) -> int:
    "Price of an item in the shop"
    if item == "ghost": raise ValueError("no such item")
    return len(item)
s.run("streamable-http", port=int(sys.argv[1]))
"""


@pytest.fixture(scope="module")
def web():
    with provider() as p:
        yield p


@pytest.fixture(scope="module")
def aws(launch, tmp_path_factory):
    url = launch(tmp_path_factory.mktemp("gateway"))[1]
    return type("Aws", (), {"url": url, "control": client("bedrock-agentcore-control", url), "client": staticmethod(lambda n: client(n, url))})


@pytest.fixture(scope="module")
def shop():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    p = subprocess.Popen([sys.executable, "-c", SERVER, str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    until(lambda: socket.socket().connect_ex(("127.0.0.1", port)) == 0)
    yield f"http://localhost:{port}/mcp"
    p.terminate()


@pytest.fixture(scope="module")
def function(aws):
    def go(code):
        name = f"g-{uuid.uuid4().hex[:8]}"
        arn = aws.client("lambda").create_function(FunctionName=name, Runtime="python3.13", Handler="app.handler", Role=ROLE, Code={"ZipFile": pack({"app.py": code})}, Timeout=20)["FunctionArn"]
        aws.client("lambda").get_waiter("function_active_v2").wait(FunctionName=name)
        return arn
    return go


def make(aws, **kw):
    g = aws.control.create_gateway(**{"name": f"G-{uuid.uuid4().hex[:8]}", "roleArn": ROLE, "protocolType": "MCP", "authorizerType": "NONE", **kw})
    assert g["status"] == "CREATING"
    return g


def add(aws, g, conf, credentials=None, name="t1", want="READY", **kw):
    family = "http" if "agentcoreRuntime" in conf else "mcp"
    t = aws.control.create_gateway_target(gatewayIdentifier=g["gatewayId"], name=name, targetConfiguration={family: conf}, **({"credentialProviderConfigurations": credentials} if credentials else {}), **kw)
    r = until(lambda: (r := aws.control.get_gateway_target(gatewayIdentifier=g["gatewayId"], targetId=t["targetId"]))["status"] != "CREATING" and r)
    assert r["status"] == want, r.get("statusReasons")
    return r


def talk(g, go, headers={}, **kw):
    async def run():
        async with httpx2.AsyncClient(headers=headers, timeout=60) as h:
            async with Client(streamable_http_client(g["gatewayUrl"], http_client=h), **kw) as c:
                return await go(c)
    try:
        return asyncio.run(run())
    except BaseExceptionGroup as e:
        while isinstance(e, BaseExceptionGroup):
            e = e.exceptions[0]
        raise e from None


def names(g, **kw):
    return [t.name for t in talk(g, lambda c: c.list_tools(), **kw).tools]


def use(g, tool, args={}, **kw):
    r = talk(g, lambda c: c.call_tool(tool, args), **kw)
    return r.is_error, r.content[0].text


def post(url, body, headers={}):
    req = urllib.request.Request(url, json.dumps(body).encode(), {"content-type": "application/json", "accept": "application/json, text/event-stream", **headers})
    try:
        r = urllib.request.urlopen(req, timeout=60)
    except urllib.error.HTTPError as e:
        r = e
    raw = r.read()
    return r.status, r.headers, json.loads(raw) if raw[:1] == b"{" else raw.decode()


def test_gateways_and_targets(aws):
    c = aws.control
    g = make(aws, tags={"a": "b"}, description="d")
    assert re.fullmatch(r"g-[0-9a-f]{8}-\w{10}", g["gatewayId"]) and g["gatewayUrl"].endswith("/mcp") and g["createdAt"].year >= 2026
    assert c.list_tags_for_resource(resourceArn=g["gatewayArn"])["tags"] == {"a": "b"}
    assert c.get_gateway(gatewayIdentifier=g["gatewayId"])["status"] == "READY"
    c.update_gateway(gatewayIdentifier=g["gatewayId"], name=g["name"], roleArn=ROLE, authorizerType="NONE", description="e")
    assert c.get_gateway(gatewayIdentifier=g["gatewayId"])["description"] == "e"
    assert g["gatewayId"] in [x["gatewayId"] for x in c.list_gateways()["items"]]
    assert g["gatewayId"] in [w["name"] for w in c.list_workload_identities()["workloadIdentities"]]
    fails("ConflictException", "already exists", c.create_gateway, name=g["name"], roleArn=ROLE, authorizerType="NONE")
    fails("ValidationException", "hyphens", c.create_gateway, name="a_b", roleArn=ROLE, authorizerType="NONE")
    fails("ValidationException", "discoveryUrl", c.create_gateway, name="a", roleArn=ROLE, authorizerType="CUSTOM_JWT")
    fails("NotImplemented", "policyEngine", c.create_gateway, name="a", roleArn=ROLE, authorizerType="NONE", policyEngineConfiguration={"arn": "arn:aws:bedrock-agentcore:us-east-1:000000000000:policy-engine/x-0123456789", "mode": "ENFORCE"})
    t = add(aws, g, {"openApiSchema": {"inlinePayload": "{}"}}, want="FAILED")
    assert "OpenAPI versions" in t["statusReasons"][0]
    fails("NotImplemented", "smithyModel", c.create_gateway_target, gatewayIdentifier=g["gatewayId"], name="s", targetConfiguration={"mcp": {"smithyModel": {"inlinePayload": "{}"}}})
    fails("ConflictException", "targets", c.delete_gateway, gatewayIdentifier=g["gatewayId"])
    assert [x["name"] for x in c.list_gateway_targets(gatewayIdentifier=g["gatewayId"])["items"]] == ["t1"]
    c.delete_gateway_target(gatewayIdentifier=g["gatewayId"], targetId=t["targetId"])
    c.delete_gateway(gatewayIdentifier=g["gatewayId"])
    fails("ResourceNotFoundException", "not found", c.get_gateway, gatewayIdentifier=g["gatewayId"])


@docker
def test_functions_as_tools(aws, function):
    g = make(aws, protocolConfiguration={"mcp": {"searchType": "SEMANTIC", "instructions": "Be kind"}})
    other = {**TOOL, "name": "send_mail", "description": "Sends a letter to somebody", "inputSchema": {"type": "object", "properties": {}}}
    add(aws, g, {"lambda": {"lambdaArn": function(CODE), "toolSchema": {"inlinePayload": [TOOL, other]}}}, IAM, name="weather", metadataConfiguration={"allowedRequestHeaders": ["X-Trace"]})
    # The newest version of the protocol, and the one before it, which begins with a handshake.
    for mode in ["auto", "legacy"]:
        assert names(g, mode=mode) == ["x_amz_bedrock_agentcore_search", "weather___get_weather", "weather___send_mail"]
        bad, said = use(g, "weather___get_weather", {"city": "Oslo"}, headers={"X-Trace": "abc", "X-Other": "no"}, mode=mode)
        r = json.loads(said)
        assert not bad and r["event"] == {"city": "Oslo"} and r["custom"]["bedrockAgentCoreToolName"] == "weather___get_weather"
        assert r["custom"]["bedrockAgentCoreGatewayId"] == g["gatewayId"] and r["custom"]["bedrockAgentCorePropagatedHeaders"] == {"X-Trace": "abc"}
    assert talk(g, lambda c: asyncio.sleep(0, c.instructions), mode="legacy") == "Be kind"
    bad, said = use(g, "weather___get_weather", {"city": "Atlantis"})
    assert bad and "no such city" in said
    found = json.loads(use(g, "x_amz_bedrock_agentcore_search", {"query": "forecasts for tomorrow"})[1])["tools"]
    assert found[0]["name"] == "weather___get_weather"
    for tool, args, match in [("nope", {}, "Unknown tool"), ("weather___get_weather", {}, "city")]:
        with pytest.raises(MCPError, match=match):
            use(g, tool, args)


@docker
def test_interceptors(aws, function):
    seen = function(INTERCEPT)
    g = make(aws, interceptorConfigurations=[{"interceptor": {"lambda": {"arn": seen}}, "interceptionPoints": ["REQUEST", "RESPONSE"], "inputConfiguration": {"passRequestHeaders": True}}])
    add(aws, g, {"lambda": {"lambdaArn": function(CODE), "toolSchema": {"inlinePayload": [TOOL, {**TOOL, "name": "secret"}]}}}, IAM, metadataConfiguration={"allowedRequestHeaders": ["X-Who"]})
    assert names(g) == ["t1___get_weather"]
    r = json.loads(use(g, "t1___get_weather", {"city": "Oslo"}, headers={"X-Caller": "ann"})[1])
    assert r["event"] == {"city": "OSLO"} and r["custom"]["bedrockAgentCorePropagatedHeaders"] == {"X-Who": "ann"}
    with pytest.raises(MCPError, match="not for you"):
        use(g, "t1___get_weather", {"city": "Nowhere"})
    assert post(g["gatewayUrl"], {"jsonrpc": "2.0", "id": 1, "method": "ping"})[1]["X-Seen"] == "yes"


def test_openapi(aws, web):
    aws.control.create_api_key_credential_provider(name="pets", apiKey="k1")
    arn = aws.control.get_api_key_credential_provider(name="pets")["credentialProviderArn"]
    spec = {"openapi": "3.0.0", "info": {"title": "Pets", "version": "1"}, "servers": [{"url": web.url + "/v1"}], "paths": {
        "/pets/{id}": {"get": {"operationId": "getPet", "summary": "One pet", "parameters": [{"name": "id", "in": "path", "required": True, "schema": {"type": "string"}}, {"name": "tags", "in": "query", "schema": {"type": "array", "items": {"type": "string"}}}, {"name": "X-Mode", "in": "header", "schema": {"type": "string"}}]}},
        "/pets": {"post": {"operationId": "addPet", "requestBody": {"required": True, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Pet"}}}}}},
        "/missing": {"get": {"operationId": "gone"}}},
        "components": {"schemas": {"Pet": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}, "age": {"type": "integer"}}}}}}
    s3 = aws.client("s3")
    s3.create_bucket(Bucket="specs")
    s3.put_object(Bucket="specs", Key="a b.json", Body=json.dumps(spec))
    g = make(aws)
    add(aws, g, {"openApiSchema": {"s3": {"uri": "s3://specs/a b.json"}}}, [{"credentialProviderType": "API_KEY", "credentialProvider": {"apiKeyCredentialProvider": {"providerArn": arn, "credentialLocation": "QUERY_PARAMETER", "credentialParameterName": "key"}}}])
    tools = {t.name: t for t in talk(g, lambda c: c.list_tools()).tools}
    assert set(tools) == {"t1___getPet", "t1___addPet", "t1___gone"} and tools["t1___addPet"].input_schema["required"] == ["name"]
    r = json.loads(use(g, "t1___getPet", {"id": "a/b", "tags": ["x", "y"], "X-Mode": "m"})[1])
    assert r["path"] == "/v1/pets/a%2Fb?key=k1&tags=x&tags=y" and r["headers"]["x-mode"] == "m"
    assert json.loads(use(g, "t1___addPet", {"name": "Rex", "age": 3})[1])["body"] == {"name": "Rex", "age": 3}
    assert use(g, "t1___gone")[0] is True


def test_oauth_targets(aws, web):
    conf = lambda **kw: {"customOauth2ProviderConfig": {"oauthDiscovery": {"discoveryUrl": web.url + "/.well-known/openid-configuration"}, "clientId": "me", "clientSecret": "s3cret", **kw}}
    new = lambda n, **kw: aws.control.create_oauth2_credential_provider(name=n, credentialProviderVendor="CustomOauth2", oauth2ProviderConfigInput=conf(**kw))["credentialProviderArn"]
    own, swap = new("gw-own"), new("gw-swap", onBehalfOfTokenExchangeConfig={"grantType": "TOKEN_EXCHANGE"})
    spec = json.dumps({"openapi": "3.1.0", "servers": [{"url": web.url}], "paths": {"/me": {"get": {"operationId": "me"}}}})
    oauth = lambda arn, **kw: [{"credentialProviderType": "OAUTH", "credentialProvider": {"oauthCredentialProvider": {"providerArn": arn, "scopes": ["read"], **kw}}}]
    g = make(aws, authorizerType="CUSTOM_JWT", authorizerConfiguration={"customJWTAuthorizer": {"discoveryUrl": web.url + "/.well-known/openid-configuration", "allowedAudience": ["app"]}})
    add(aws, g, {"openApiSchema": {"inlinePayload": spec}}, oauth(own), name="own")
    add(aws, g, {"openApiSchema": {"inlinePayload": spec}}, oauth(swap, grantType="TOKEN_EXCHANGE"), name="swap")
    add(aws, g, {"openApiSchema": {"inlinePayload": spec}}, [{"credentialProviderType": "JWT_PASSTHROUGH"}], name="pass")
    add(aws, g, {"openApiSchema": {"inlinePayload": spec}}, oauth(own, grantType="AUTHORIZATION_CODE", defaultReturnUrl="http://localhost:1/done"), name="person")
    token = web.token()
    who = {"Authorization": f"Bearer {token}"}
    sent = lambda tool: json.loads(use(g, tool, headers=who)[1])["headers"]["authorization"]
    assert sent("own___me").startswith("Bearer client_credentials") and sent("swap___me").startswith("Bearer token-exchange") and sent("pass___me") == f"Bearer {token}"
    assert any(f.get("subject_token") == token for f in web.seen)
    # A tool that acts for a person asks them to sign in first.
    aws.control.update_workload_identity(name=g["gatewayId"], allowedResourceOauth2ReturnUrls=["http://localhost:1/done"])
    body = post(g["gatewayUrl"], {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "person___me", "arguments": {}}}, who)[2]
    assert body["error"]["code"] == -32042 and "/identities/oauth2/authorize" in body["error"]["data"]["elicitations"][0]["url"]


def test_who_may_call(aws, web):
    rules = {"discoveryUrl": web.url + "/.well-known/openid-configuration", "allowedClients": ["c1"], "allowedScopes": ["use"], "customClaims": [{"inboundTokenClaimName": "team", "inboundTokenClaimValueType": "STRING_ARRAY", "authorizingClaimMatchValue": {"claimMatchValue": {"matchValueString": "red"}, "claimMatchOperator": "CONTAINS"}}]}
    g = make(aws, authorizerType="CUSTOM_JWT", authorizerConfiguration={"customJWTAuthorizer": rules})
    ping = lambda token=None: post(g["gatewayUrl"], {"jsonrpc": "2.0", "id": 1, "method": "ping"}, {"Authorization": f"Bearer {token}"} if token else {})
    good = dict(client_id="c1", scope="read use", team=["red", "blue"])
    assert ping(web.token(**good))[0] == 200 and ping(web.token(alg="ES256", **good))[0] == 200
    status, headers, _ = ping()
    where = re.search('resource_metadata="(.+?)"', headers["WWW-Authenticate"])[1]
    about = json.load(urllib.request.urlopen(where))
    assert status == 401 and about["authorization_servers"] == [web.url] and about["resource"] == g["gatewayUrl"]
    from cryptography.hazmat.primitives.asymmetric import rsa
    for wrong, status in [({"exp": time.time() - 1}, 401), ({"client_id": "c2"}, 401), ({"team": ["blue"]}, 401), ({"iss": "http://other"}, 401), ({"key": rsa.generate_private_key(65537, 2048)}, 401), ({"scope": "read"}, 403)]:
        assert ping(web.token(**{**good, **wrong}))[0] == status, wrong
    signed = make(aws, authorizerType="AWS_IAM")
    assert post(signed["gatewayUrl"], {"jsonrpc": "2.0", "id": 1, "method": "ping"})[0] == 403


def test_mcp_servers(aws, shop):
    g = make(aws, exceptionLevel="DEBUG")
    t = add(aws, g, {"mcpServer": {"endpoint": shop}}, name="shop")
    add(aws, g, {"mcpServer": {"endpoint": shop, "listingMode": "DYNAMIC"}}, name="live")
    assert t["lastSynchronizedAt"] and names(g) == ["shop___price", "live___price"]
    assert use(g, "shop___price", {"item": "lamp"}) == (False, "4") and use(g, "live___price", {"item": "ox"})[1] == "2"
    assert use(g, "shop___price", {"item": "ghost"})[0] is True
    r = aws.control.synchronize_gateway_targets(gatewayIdentifier=g["gatewayId"], targetIdList=[t["targetId"]])
    assert r["targets"][0]["status"] == "SYNCHRONIZING"
    until(lambda: aws.control.get_gateway_target(gatewayIdentifier=g["gatewayId"], targetId=t["targetId"])["status"] == "READY")
    add(aws, g, {"mcpServer": {"endpoint": "http://localhost:9/mcp"}}, name="dead", want="FAILED")
    add(aws, g, {"mcpServer": {"endpoint": "https://real.execute-api.us-east-1.amazonaws.com/mcp"}}, name="real", want="FAILED")


@docker
def test_rest_apis(aws, function):
    api = aws.client("apigateway")
    arn = function("def handler(e, c): return {'statusCode': 200, 'body': e['path'] + str(e['queryStringParameters']) + str(e['body'])}")
    id = api.create_rest_api(name="orders")["id"]
    root = api.get_resources(restApiId=id)["items"][0]["id"]
    orders = api.create_resource(restApiId=id, parentId=root, pathPart="orders")["id"]
    one = api.create_resource(restApiId=id, parentId=orders, pathPart="{id}")["id"]
    for r, m, kw in [(one, "GET", {"operationName": "getOrder", "requestParameters": {"method.request.querystring.full": False}}), (orders, "POST", {}), (orders, "DELETE", {})]:
        api.put_method(restApiId=id, resourceId=r, httpMethod=m, authorizationType="NONE", **kw)
        api.put_integration(restApiId=id, resourceId=r, httpMethod=m, type="AWS_PROXY", integrationHttpMethod="POST", uri=f"arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/{arn}/invocations")
    api.create_deployment(restApiId=id, stageName="dev")
    g = make(aws)
    add(aws, g, {"apiGateway": {"restApiId": id, "stage": "dev", "apiGatewayToolConfiguration": {"toolFilters": [{"filterPath": "/orders/*", "methods": ["GET"]}, {"filterPath": "/orders", "methods": ["POST"]}], "toolOverrides": [{"name": "addOrder", "path": "/orders", "method": "POST", "description": "New order"}]}}}, IAM)
    assert set(names(g)) == {"t1___getOrder", "t1___addOrder"}
    assert use(g, "t1___getOrder", {"id": "7", "full": "yes"}) == (False, "/orders/7{'full': 'yes'}None")
    add(aws, g, {"apiGateway": {"restApiId": id, "stage": "prod", "apiGatewayToolConfiguration": {"toolFilters": [{"filterPath": "/*", "methods": ["GET"]}]}}}, IAM, name="t2", want="FAILED")


@docker
def test_agents_behind_a_gateway(aws, web):
    from test_agentcore import IMAGE, config, settle
    import pathlib
    subprocess.run(["docker", "build", "-q", "-t", IMAGE, pathlib.Path(__file__).parent / "agent"], check=True, capture_output=True)
    rules = {"customJWTAuthorizer": {"discoveryUrl": web.url + "/.well-known/openid-configuration", "allowedAudience": ["app"]}}
    a = aws.control.create_agent_runtime(agentRuntimeName=f"t{uuid.uuid4().hex[:8]}", **config(), authorizerConfiguration=rules, requestHeaderConfiguration={"requestHeaderAllowlist": ["Authorization"]})
    assert settle(aws.control, a["agentRuntimeId"])["status"] == "READY"
    # The agent takes tokens only. It learns who is calling, and gets a pass to fetch that person's tokens.
    fails("AccessDeniedException", "mismatch", aws.client("bedrock-agentcore").invoke_agent_runtime, agentRuntimeArn=a["agentRuntimeArn"], payload=b"{}")
    import urllib.parse
    direct = f"{aws.url}/runtimes/{urllib.parse.quote(a['agentRuntimeArn'], safe='')}/invocations?qualifier=DEFAULT"
    who = {"Authorization": f"Bearer {web.token()}"}
    assert post(direct, {}, {"Authorization": "Bearer a.b.c"})[0] == 401
    session = {"X-Amzn-Bedrock-AgentCore-Runtime-Session-Id": "s" * 40}
    status, headers, r = post(direct, {}, {**who, **session})
    assert status == 200 and r["headers"]["authorization"] == who["Authorization"]
    aws.control.create_api_key_credential_provider(name="agents", apiKey="for-agents")
    assert aws.client("bedrock-agentcore").get_resource_api_key(workloadIdentityToken=r["headers"]["workloadaccesstoken"], resourceCredentialProviderName="agents")["apiKey"] == "for-agents"
    g = make(aws, authorizerType="CUSTOM_JWT", authorizerConfiguration=rules)
    add(aws, g, {"agentcoreRuntime": {"arn": a["agentRuntimeArn"]}}, [{"credentialProviderType": "JWT_PASSTHROUGH"}], name="agent")
    url = g["gatewayUrl"].replace("/mcp", "/agent/invocations")
    assert post(url, {}, {**who, **session})[2]["count"] == 2, "the same session reaches the same container"
    assert post(url, {"stream": True}, {**who, **session})[2].count("data:") == 3
    aws.control.delete_agent_runtime(agentRuntimeId=a["agentRuntimeId"])


def test_sessions_and_streams(aws, web):
    g = make(aws, protocolConfiguration={"mcp": {"sessionConfiguration": {"sessionTimeoutInSeconds": 900}, "streamingConfiguration": {"enableResponseStreaming": True}, "supportedVersions": ["2025-06-18"]}})
    add(aws, g, {"openApiSchema": {"inlinePayload": json.dumps({"openapi": "3.0.1", "servers": [{"url": web.url}], "paths": {"/a": {"get": {"operationId": "a"}}}})}}, [{"credentialProviderType": "JWT_PASSTHROUGH"}])
    say = lambda method, params={}, **h: post(g["gatewayUrl"], {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}, h)
    _, headers, body = say("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "x", "version": "1"}})
    assert body["result"]["protocolVersion"] == "2025-06-18"
    session = {"Mcp-Session-Id": headers["Mcp-Session-Id"]}
    assert say("ping", **session)[0] == 200 and say("ping", **{"Mcp-Session-Id": "unknown"})[0] == 404
    status, headers, body = say("tools/call", {"name": "t1___a"}, **session)
    assert headers["content-type"] == "text/event-stream" and "internal error" in body, "reasons are hidden unless the gateway is set to DEBUG"
    assert say("prompts/list")[2]["error"]["code"] == -32601
