"""API Gateway: HTTP, REST and WebSocket APIs, with X-Ray traces."""
import base64, http.server, io, json, os, pathlib, subprocess, sys, threading, time, urllib.error, urllib.request, uuid, zipfile

import pytest
from botocore.exceptions import ClientError
from conftest import client
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import padding, rsa
from lambdas import ROLE, function

pytestmark = pytest.mark.skipif(subprocess.run(["docker", "info"], capture_output=True).returncode != 0, reason="needs Docker")

ECHO = '''
import json, base64
def handler(e, c):
    p = e.get("rawPath") or e.get("path")
    if p and p.endswith("/fail"): raise ValueError("boom")
    if p and p.endswith("/wrong"): return "just text" if "version" not in e else {"statusCode": "no"}
    if p and p.endswith("/image"): return {"statusCode": 200, "headers": {"Content-Type": "image/png"}, "body": base64.b64encode(b"\\x89PNG").decode(), "isBase64Encoded": True}
    return {"statusCode": 200, "headers": {"X-From": "lambda"}, "body": json.dumps(e)}
'''
GUARD = '''
def handler(e, c):
    token = e.get("authorizationToken") or (e.get("headers") or {}).get("authorization") or (e.get("headers") or {}).get("Authorization") or (e.get("queryStringParameters") or {}).get("token")
    if e.get("version") == "2.0": return {"isAuthorized": token == "good", "context": {"user": "ann"}}
    if token == "none": raise Exception("Unauthorized")
    return {"principalId": "ann", "context": {"n": 5}, "policyDocument": {"Version": "2012-10-17", "Statement": [{"Action": "execute-api:Invoke", "Effect": "Allow" if token == "good" else "Deny", "Resource": e["methodArn"]}]}}
'''


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory):
    return launch(tmp_path_factory.mktemp("api"))[1]


@pytest.fixture(scope="module")
def aws(url):
    made = {}
    return lambda name: made.setdefault(name, client(name, url))


@pytest.fixture(scope="module")
def echo(aws):
    return function(aws("lambda"), ECHO)


@pytest.fixture(scope="module")
def guard(aws):
    return function(aws("lambda"), GUARD)


@pytest.fixture(scope="module")
def web():
    """Another web server, with a sign-in service's keys."""
    key = rsa.generate_private_key(65537, 2048)
    b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            n = key.public_key().public_numbers()
            body = {"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "method": self.command, "body": self.rfile.read(int(self.headers.get("content-length") or 0)).decode()}
            if self.path.endswith("openid-configuration"):
                body = {"jwks_uri": f"http://localhost:{self.server.server_port}/keys"}
            if self.path == "/keys":
                body = {"keys": [{"kid": "k1", "kty": "RSA", "n": b64(n.n.to_bytes(256, "big")), "e": b64(n.e.to_bytes(3, "big"))}]}
            if self.path == "/slow":
                time.sleep(2)
            self.send_response(404 if self.path == "/missing" else 200)
            self.send_header("Content-Type", "application/json")
            self.send_header("X-Web", "yes")
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())
        do_POST = do_PUT = do_GET
        log_message = lambda *a: None

    s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    issuer = f"http://localhost:{s.server_port}"

    def token(kid="k1", key=key, **claims):
        parts = b64(json.dumps({"alg": "RS256", "kid": kid}).encode()) + "." + b64(json.dumps({"iss": issuer, "aud": "app", "exp": time.time() + 60, "scope": "read", **claims}).encode())
        return parts + "." + b64(key.sign(parts.encode(), padding.PKCS1v15(), hashes.SHA256()))
    yield type("Web", (), {"url": issuer, "token": staticmethod(token)})
    s.shutdown()


@pytest.fixture(scope="module")
def fetch(url):
    def go(api, path="/", method="GET", data=None, headers={}):
        req = urllib.request.Request(url + path, method=method, data=data if data is None or isinstance(data, bytes) else json.dumps(data).encode(), headers={"Host": f"{api}.execute-api.us-east-1.localhost:4566", "Content-Type": "application/json", **headers})
        try:
            r = urllib.request.urlopen(req, timeout=60)
        except urllib.error.HTTPError as e:
            r = e
        body = r.read()
        try:
            body = json.loads(body)
        except ValueError:
            pass
        return r.status, r.headers, body
    return go


def fails(code, match, call, **kw):
    with pytest.raises(ClientError, match=match) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code


# ---- HTTP APIs ----

@pytest.fixture(scope="module")
def http_api(aws, echo, guard, web):
    v2 = aws("apigatewayv2")
    api = v2.create_api(Name="shop", ProtocolType="HTTP", CorsConfiguration={"AllowOrigins": ["http://localhost:3000"], "AllowMethods": ["GET", "POST"], "AllowHeaders": ["x-a"], "MaxAge": 60})["ApiId"]
    add = lambda **kw: "integrations/" + v2.create_integration(ApiId=api, **kw)["IntegrationId"]
    two = add(IntegrationType="AWS_PROXY", IntegrationUri=echo, PayloadFormatVersion="2.0")
    one = add(IntegrationType="AWS_PROXY", IntegrationUri=echo, PayloadFormatVersion="1.0")
    web_i = add(IntegrationType="HTTP_PROXY", IntegrationMethod="ANY", IntegrationUri=web.url + "/sub/{proxy}", RequestParameters={"append:header.x-added": "$request.querystring.q", "overwrite:querystring.z": "$context.apiId"}, ResponseParameters={"200": {"overwrite:header.x-web": "changed", "overwrite:statuscode": "203"}})
    slow = add(IntegrationType="HTTP_PROXY", IntegrationMethod="GET", IntegrationUri=web.url + "/slow", TimeoutInMillis=200)
    aws("sqs").create_queue(QueueName="orders")
    queue = add(IntegrationType="AWS_PROXY", IntegrationSubtype="SQS-SendMessage", PayloadFormatVersion="1.0", CredentialsArn=ROLE, RequestParameters={"QueueUrl": "http://x/000000000000/orders", "MessageBody": "$request.body.item"})
    lam = v2.create_authorizer(ApiId=api, Name="fn", AuthorizerType="REQUEST", AuthorizerUri=f"arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/{guard}/invocations", IdentitySource=["$request.header.Authorization"], AuthorizerPayloadFormatVersion="2.0", EnableSimpleResponses=True)["AuthorizerId"]
    jwt = v2.create_authorizer(ApiId=api, Name="jwt", AuthorizerType="JWT", IdentitySource=["$request.header.Authorization"], JwtConfiguration={"Issuer": web.url, "Audience": ["app"]})["AuthorizerId"]
    for key, target, kw in [("GET /items/{id}", two, {}), ("ANY /items/{id}", one, {}), ("GET /items/special", one, {}), ("ANY /web/{proxy+}", web_i, {}), ("GET /slow", slow, {}), ("POST /orders", queue, {}), ("GET /fail", two, {}), ("GET /wrong", one, {}),
                            ("GET /guarded", two, {"AuthorizationType": "CUSTOM", "AuthorizerId": lam}), ("GET /jwt", two, {"AuthorizationType": "JWT", "AuthorizerId": jwt}), ("GET /scoped", two, {"AuthorizationType": "JWT", "AuthorizerId": jwt, "AuthorizationScopes": ["write"]})]:
        v2.create_route(ApiId=api, RouteKey=key, Target=target, **kw)
    v2.create_stage(ApiId=api, StageName="$default", AutoDeploy=True, StageVariables={"env": "dev"})
    return api


def test_http_routes_and_events(http_api, fetch):
    s, h, e = fetch(http_api, "/items/a%20b?x=1&x=2", headers={"Cookie": "k=v", "X-Custom": "c"})
    assert s == 200 and h["X-From"] == "lambda" and h["Content-Type"] == "application/json"
    assert (e["version"], e["routeKey"], e["rawPath"], e["pathParameters"], e["stageVariables"], e["cookies"], e["queryStringParameters"]) == ("2.0", "GET /items/{id}", "/items/a%20b", {"id": "a b"}, {"env": "dev"}, ["k=v"], {"x": "1,2"})
    assert e["headers"]["x-custom"] == "c" and e["requestContext"]["stage"] == "$default" and "body" not in e
    s, _, e = fetch(http_api, "/items/7", "POST", {"a": 1})
    assert (e["version"], e["resource"], e["httpMethod"], json.loads(e["body"]), e["requestContext"]["resourcePath"]) == ("1.0", "/items/{id}", "POST", {"a": 1}, "/items/{id}")
    assert fetch(http_api, "/items/special")[2]["resource"] == "/items/special"
    assert fetch(http_api, "/nothing")[::2] == (404, {"message": "Not Found"})
    assert fetch(http_api, "/fail")[::2] == (500, {"message": "Internal Server Error"})
    assert fetch(http_api, "/wrong")[0] == 500


def test_http_cors(http_api, fetch):
    ask = {"Origin": "http://localhost:3000", "Access-Control-Request-Method": "POST"}
    s, h, _ = fetch(http_api, "/items/1", "OPTIONS", headers=ask)
    assert s == 204 and h["Access-Control-Allow-Origin"] == "http://localhost:3000" and h["Access-Control-Allow-Methods"] == "GET,POST" and h["Access-Control-Max-Age"] == "60"
    assert fetch(http_api, "/items/1", headers={"Origin": "http://localhost:3000"})[1]["Access-Control-Allow-Origin"] == "http://localhost:3000"
    assert "Access-Control-Allow-Origin" not in fetch(http_api, "/items/1", headers={"Origin": "http://localhost:4000"})[1]


def test_http_proxy_and_services(http_api, fetch, aws):
    s, h, e = fetch(http_api, "/web/a/b?q=1", "POST", b"hi", {"Content-Type": "text/plain"})
    assert s == 203 and h["X-Web"] == "changed" and e["path"].startswith("/sub/a/b?") and f"z={http_api}" in e["path"] and (e["headers"]["x-added"], e["body"], e["method"]) == ("1", "hi", "POST")
    assert fetch(http_api, "/slow")[0] == 504
    s, _, e = fetch(http_api, "/orders", "POST", {"item": "book"})
    assert s == 200 and e["MessageId"]
    q = aws("sqs").get_queue_url(QueueName="orders")["QueueUrl"]
    assert aws("sqs").receive_message(QueueUrl=q)["Messages"][0]["Body"] == "book"


def test_http_authorizers(http_api, fetch, web):
    other = rsa.generate_private_key(65537, 2048)
    assert fetch(http_api, "/guarded")[::2] == (401, {"message": "Unauthorized"})
    assert fetch(http_api, "/guarded", headers={"Authorization": "bad"})[0] == 403
    s, _, e = fetch(http_api, "/guarded", headers={"Authorization": "good"})
    assert s == 200 and e["requestContext"]["authorizer"]["lambda"] == {"user": "ann"}
    go = lambda path="/jwt", **kw: fetch(http_api, path, headers={"Authorization": "Bearer " + web.token(**kw)})
    s, _, e = go(sub="u1", groups=["a", "b"])
    assert s == 200 and e["requestContext"]["authorizer"]["jwt"]["claims"]["sub"] == "u1" and e["requestContext"]["authorizer"]["jwt"]["claims"]["groups"] == "[a b]"
    assert [go(**kw)[0] for kw in ({"exp": 1}, {"aud": "x"}, {"iss": "http://x"}, {"kid": "k2"}, {"key": other}, {"path": "/scoped"}, {"path": "/scoped", "scope": "read write"})] == [401, 401, 401, 401, 401, 403, 200]


def test_http_management(aws, echo, fetch):
    v2 = aws("apigatewayv2")
    quick = v2.create_api(Name="quick", ProtocolType="HTTP", Target=echo, Tags={"a": "b"})
    id = quick["ApiId"]
    assert quick["ApiEndpoint"].startswith(f"http://{id}.execute-api.us-east-1.localhost:") and fetch(id, "/any/thing")[2]["routeKey"] == "$default"
    route = v2.get_routes(ApiId=id)["Items"][0]
    fails("ConflictException", "already exists", v2.create_route, ApiId=id, RouteKey="$default")
    fails("BadRequestException", "formatted", v2.create_route, ApiId=id, RouteKey="items")
    fails("ConflictException", "referenced", v2.delete_integration, ApiId=id, IntegrationId=route["Target"].split("/")[1])
    # A stage without automatic deployment keeps what was deployed.
    d = v2.create_deployment(ApiId=id)["DeploymentId"]
    v2.create_stage(ApiId=id, StageName="v1", DeploymentId=d)
    v2.delete_route(ApiId=id, RouteId=route["RouteId"])
    assert fetch(id, "/v1/x")[2]["rawPath"] == "/v1/x" and fetch(id, "/x")[0] == 404
    v2.update_api(ApiId=id, Name="renamed")
    assert v2.get_api(ApiId=id)["Name"] == "renamed" and "renamed" in [a["Name"] for a in v2.get_apis()["Items"]]
    arn = f"arn:aws:apigateway:us-east-1::/apis/{id}"
    v2.tag_resource(ResourceArn=arn, Tags={"c": "d"})
    v2.untag_resource(ResourceArn=arn, TagKeys=["a"])
    assert v2.get_tags(ResourceArn=arn)["Tags"] == {"c": "d"}
    v2.delete_api(ApiId=id)
    fails("NotFoundException", "Invalid API identifier", v2.get_api, ApiId=id)


# ---- REST APIs ----

class Rest:
    def __init__(self, aws, **kw):
        self.g = aws("apigateway")
        a = self.g.create_rest_api(name=f"r-{uuid.uuid4().hex[:6]}", **kw)
        self.id, self.paths = a["id"], {"/": a["rootResourceId"]}

    def at(self, path):
        if path not in self.paths:
            up, part = path.rsplit("/", 1)
            self.paths[path] = self.g.create_resource(restApiId=self.id, parentId=self.at(up or "/"), pathPart=part)["id"]
        return self.paths[path]

    def add(self, method, path, integration, responses={}, **kw):
        at = {"restApiId": self.id, "resourceId": self.at(path), "httpMethod": method}
        self.g.put_method(**at, **{"authorizationType": "NONE", **kw})
        self.g.put_integration(**at, **integration)
        for code, r in responses.items():
            self.g.put_method_response(**at, statusCode=code, responseParameters={k: False for k in r.get("responseParameters", {})})
            self.g.put_integration_response(**at, statusCode=code, **r)

    def deploy(self, stage="dev", **kw):
        return self.g.create_deployment(restApiId=self.id, stageName=stage, **kw)["id"]


def proxy(arn):
    return {"type": "AWS_PROXY", "integrationHttpMethod": "POST", "uri": f"arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/{arn}/invocations"}


def test_rest_proxy(aws, echo, fetch):
    r = Rest(aws, binaryMediaTypes=["image/png"])
    for p in ["/pets/{id}", "/fail", "/wrong", "/image"]:
        r.add("GET", p, proxy(echo))
    r.add("ANY", "/{all+}", proxy(echo))
    r.deploy(variables={"env": "dev"})
    s, h, e = fetch(r.id, "/dev/pets/7?a=1&a=2", headers={"User-Agent": "me", "X-Many": "1"})
    assert s == 200 and h["X-From"] == "lambda"
    assert (e["resource"], e["path"], e["pathParameters"], e["queryStringParameters"], e["multiValueQueryStringParameters"], e["stageVariables"], e["body"]) == ("/pets/{id}", "/pets/7", {"id": "7"}, {"a": "2"}, {"a": ["1", "2"]}, {"env": "dev"}, None)
    assert e["requestContext"]["path"] == "/dev/pets/7" and e["requestContext"]["stage"] == "dev" and e["headers"]["User-Agent"] == "me" and "version" not in e
    assert fetch(r.id, "/dev/x/y", "PUT", b"text")[2]["body"] == "text"
    assert fetch(r.id, "/dev/fail")[::2] == (502, {"message": "Internal server error"}) == fetch(r.id, "/dev/wrong")[::2]
    assert fetch(r.id, "/dev/image", headers={"Accept": "image/png"})[2] == b"\x89PNG" and fetch(r.id, "/dev/image")[2] == base64.b64encode(b"\x89PNG")
    assert fetch(r.id, "/dev/")[::2] == (403, {"message": "Missing Authentication Token"})
    # Changes only show after another deployment.
    r.add("GET", "/pets", proxy(echo))
    assert fetch(r.id, "/dev/pets")[0] == 403  # the resource is there, but has no methods yet
    r.deploy()
    assert fetch(r.id, "/dev/pets")[2]["resource"] == "/pets"


def test_rest_templates(aws, fetch, web):
    r = Rest(aws)
    # The usual way to answer a browser's preflight request.
    r.add("OPTIONS", "/x", {"type": "MOCK", "requestTemplates": {"application/json": '{"statusCode": 200}'}}, {"200": {"responseParameters": {"method.response.header.Access-Control-Allow-Origin": "'*'", "method.response.header.Access-Control-Allow-Methods": "'GET,OPTIONS'"}}})
    f = function(aws("lambda"), 'def handler(e, c):\n    if e["n"] < 0: raise ValueError("BadInput: negative")\n    return {"double": e["n"] * 2, "who": e["who"]}')
    r.add("POST", "/double/{who}", {**proxy(f), "type": "AWS", "requestTemplates": {"application/json": '#set($b = $input.path(\'$\'))\n{"n": $b.n, "who": "$input.params(\'who\')"}'}, "passthroughBehavior": "NEVER"},
          {"200": {"responseTemplates": {"application/json": '{"result": $input.json(\'$.double\'), "who": $input.json(\'$.who\')}'}}, "422": {"selectionPattern": "BadInput.*", "responseTemplates": {"application/json": '{"problem": "$util.escapeJavaScript($input.path(\'$.errorMessage\'))"}'}}})
    aws("dynamodb").create_table(TableName="pets", KeySchema=[{"AttributeName": "id", "KeyType": "HASH"}], AttributeDefinitions=[{"AttributeName": "id", "AttributeType": "S"}], BillingMode="PAY_PER_REQUEST")
    r.add("PUT", "/pets/{id}", {"type": "AWS", "integrationHttpMethod": "POST", "uri": "arn:aws:apigateway:us-east-1:dynamodb:action/PutItem", "credentials": ROLE, "requestTemplates": {"application/json": '{"TableName": "pets", "Item": {"id": {"S": "$input.params(\'id\')"}, "n": {"S": $input.json(\'$.name\')}}}'}}, {"200": {}, "400": {"selectionPattern": "4\\d\\d"}})
    q = aws("sqs").create_queue(QueueName="from-rest")["QueueUrl"]
    r.add("POST", "/queue", {"type": "AWS", "integrationHttpMethod": "POST", "uri": "arn:aws:apigateway:us-east-1:sqs:path/000000000000/from-rest", "requestParameters": {"integration.request.header.Content-Type": "'application/x-www-form-urlencoded'"}, "requestTemplates": {"application/json": "Action=SendMessage&MessageBody=$util.urlEncode($input.body)"}}, {"200": {"responseTemplates": {"application/json": '{"id": "$input.path(\'$.SendMessageResponse.SendMessageResult.MessageId\')"}'}}})
    r.add("GET", "/web/{p}", {"type": "HTTP", "integrationHttpMethod": "GET", "uri": web.url + "/{p}", "requestParameters": {"integration.request.path.p": "method.request.path.p", "integration.request.header.x-stage": "context.stage"}}, {"200": {"responseParameters": {"method.response.header.x-got": "integration.response.header.x-web"}}, "404": {"selectionPattern": "404", "responseTemplates": {"application/json": "#set($context.responseOverride.status = 418){}"}}})
    r.deploy()
    s, h, _ = fetch(r.id, "/dev/x", "OPTIONS")
    assert s == 200 and h["Access-Control-Allow-Origin"] == "*" and h["Access-Control-Allow-Methods"] == "GET,OPTIONS"
    assert fetch(r.id, "/dev/double/ann", "POST", {"n": 4})[::2] == (200, {"result": 8, "who": "ann"})
    assert fetch(r.id, "/dev/double/ann", "POST", {"n": -1})[::2] == (422, {"problem": "BadInput: negative"})
    assert fetch(r.id, "/dev/double/ann", "POST", b"n", {"Content-Type": "text/plain"})[0] == 415
    assert fetch(r.id, "/dev/pets/3", "PUT", {"name": 'Re"x'})[0] == 200
    assert aws("dynamodb").get_item(TableName="pets", Key={"id": {"S": "3"}})["Item"]["n"] == {"S": 'Re"x'}
    s, _, b = fetch(r.id, "/dev/queue", "POST", {"a": "b&c"})
    m = aws("sqs").receive_message(QueueUrl=q)["Messages"][0]
    assert s == 200 and b["id"] == m["MessageId"] and json.loads(m["Body"]) == {"a": "b&c"}
    s, h, b = fetch(r.id, "/dev/web/hello")
    assert b["path"] == "/hello" and b["headers"]["x-stage"] == "dev" and h["x-got"] == "yes"
    assert fetch(r.id, "/dev/web/missing")[0] == 418


def test_rest_checks(aws, echo, guard, fetch):
    r = Rest(aws)
    g = r.g
    g.create_model(restApiId=r.id, name="Pet", contentType="application/json", schema=json.dumps({"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}}))
    v = g.create_request_validator(restApiId=r.id, name="all", validateRequestBody=True, validateRequestParameters=True)["id"]
    r.add("POST", "/pets", proxy(echo), requestValidatorId=v, requestModels={"application/json": "Pet"}, requestParameters={"method.request.querystring.dry": True})
    r.add("GET", "/key", proxy(echo), apiKeyRequired=True)
    uri = f"arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/{guard}/invocations"
    t = g.create_authorizer(restApiId=r.id, name="t", type="TOKEN", authorizerUri=uri, identitySource="method.request.header.Authorization")["id"]
    q = g.create_authorizer(restApiId=r.id, name="q", type="REQUEST", authorizerUri=uri, identitySource="method.request.querystring.token")["id"]
    r.add("GET", "/token", proxy(echo), authorizationType="CUSTOM", authorizerId=t)
    r.add("GET", "/query", proxy(echo), authorizationType="CUSTOM", authorizerId=q)
    g.put_gateway_response(restApiId=r.id, responseType="UNAUTHORIZED", statusCode="401", responseParameters={"gatewayresponse.header.X-Why": "'login'"}, responseTemplates={"application/json": '{"oops": $context.error.messageString}'})
    r.deploy()
    assert fetch(r.id, "/dev/pets?dry=1", "POST", {"name": "x"})[0] == 200
    assert fetch(r.id, "/dev/pets?dry=1", "POST", {"name": 5})[::2] == (400, {"message": "Invalid request body"})
    assert fetch(r.id, "/dev/pets", "POST", {"name": "x"})[::2] == (400, {"message": "Missing required request parameters: [dry]"})
    k = g.create_api_key(name="k", enabled=True)
    assert fetch(r.id, "/dev/key", headers={"x-api-key": k["value"]})[::2] == (403, {"message": "Forbidden"})
    plan = g.create_usage_plan(name="p", apiStages=[{"apiId": r.id, "stage": "dev"}])["id"]
    g.create_usage_plan_key(usagePlanId=plan, keyId=k["id"], keyType="API_KEY")
    assert fetch(r.id, "/dev/key", headers={"x-api-key": k["value"]})[0] == 200 and fetch(r.id, "/dev/key", headers={"x-api-key": "no"})[0] == 403
    s, h, b = fetch(r.id, "/dev/token")
    assert (s, h["X-Why"], b) == (401, "login", {"oops": "Unauthorized"})
    assert fetch(r.id, "/dev/token", headers={"Authorization": "none"})[0] == 401 and fetch(r.id, "/dev/token", headers={"Authorization": "bad"})[0] == 403
    assert fetch(r.id, "/dev/token", headers={"Authorization": "good"})[2]["requestContext"]["authorizer"] == {"n": 5, "principalId": "ann"}
    assert fetch(r.id, "/dev/query?token=good")[0] == 200


def test_rest_management(aws, echo):
    r = Rest(aws, tags={"a": "b"})
    g = r.g
    fails("BadRequestException", "any methods", g.create_deployment, restApiId=r.id, stageName="x")
    r.add("GET", "/a/b", proxy(echo))
    d = r.deploy()
    assert {x["path"] for x in g.get_resources(restApiId=r.id)["items"]} == {"/", "/a", "/a/b"}
    assert g.get_method(restApiId=r.id, resourceId=r.at("/a/b"), httpMethod="GET")["methodIntegration"]["type"] == "AWS_PROXY"
    fails("ConflictException", "already has this name: b", g.create_resource, restApiId=r.id, parentId=r.at("/a"), pathPart="b")
    s = g.update_stage(restApiId=r.id, stageName="dev", patchOperations=[{"op": "replace", "path": "/variables/x", "value": "1"}, {"op": "replace", "path": "/tracingEnabled", "value": "true"}, {"op": "replace", "path": "/*/*/throttling/rateLimit", "value": "5"}])
    assert s["variables"] == {"x": "1"} and s["tracingEnabled"] is True and s["methodSettings"]["*/*"]["throttlingRateLimit"] == 5
    assert g.update_rest_api(restApiId=r.id, patchOperations=[{"op": "add", "path": "/binaryMediaTypes/image~1png"}, {"op": "replace", "path": "/name", "value": "n2"}])["binaryMediaTypes"] == ["image/png"]
    fails("BadRequestException", "Active stages", g.delete_deployment, restApiId=r.id, deploymentId=d)
    fails("NotImplemented", "Cognito", g.create_authorizer, restApiId=r.id, name="c", type="COGNITO_USER_POOLS", providerARNs=["x"])
    g.delete_resource(restApiId=r.id, resourceId=r.at("/a"))
    assert len(g.get_resources(restApiId=r.id)["items"]) == 1
    g.delete_rest_api(restApiId=r.id)
    fails("NotFoundException", "Invalid REST API", g.get_rest_api, restApiId=r.id)


# ---- WebSocket APIs ----

CHAT = '''
import boto3, json, os
def handler(e, c):
    r = e["requestContext"]
    if r["eventType"] == "CONNECT" and (e.get("queryStringParameters") or {}).get("no"): return {"statusCode": 403}
    if r["eventType"] == "DISCONNECT": boto3.client("sqs").send_message(QueueUrl=os.environ["OUT"], MessageBody=r["connectionId"])
    if r["routeKey"] == "push": boto3.client("apigatewaymanagementapi").post_to_connection(ConnectionId=r["connectionId"], Data=b"pushed")
    if r["routeKey"] == "bad": raise Exception("x")
    return {"statusCode": 200, "body": json.dumps({"route": r["routeKey"], "body": e.get("body")})}
'''


def test_websocket(aws, url):
    from websockets.exceptions import ConnectionClosed, InvalidStatus
    from websockets.sync.client import connect
    v2 = aws("apigatewayv2")
    out = aws("sqs").create_queue(QueueName="gone")["QueueUrl"]
    f = function(aws("lambda"), CHAT, Environment={"Variables": {"OUT": out}})
    api = v2.create_api(Name="chat", ProtocolType="WEBSOCKET", RouteSelectionExpression="$request.body.action")
    id = api["ApiId"]
    assert api["ApiEndpoint"].startswith("ws://")
    i = v2.create_integration(ApiId=id, IntegrationType="AWS_PROXY", IntegrationUri=proxy(f)["uri"])["IntegrationId"]
    for key in ["$connect", "$disconnect", "$default", "push", "bad", "two"]:
        rid = v2.create_route(ApiId=id, RouteKey=key, Target=f"integrations/{i}", **({"RouteResponseSelectionExpression": "$default"} if key in ("two", "$default") else {}))["RouteId"]
        if key == "two":
            v2.create_route_response(ApiId=id, RouteId=rid, RouteResponseKey="$default")
    v2.create_stage(ApiId=id, StageName="dev", AutoDeploy=True)
    ws = url.replace("http", "ws") + f"/_api/{id}/dev"
    with pytest.raises(InvalidStatus) as e:
        connect(ws + "?no=1")
    assert e.value.response.status_code == 403
    m = client("apigatewaymanagementapi", f"{url}/_api/{id}/dev")
    with connect(ws) as s:
        s.send('{"action": "two", "x": 1}')
        assert json.loads(s.recv(30)) == {"route": "two", "body": '{"action": "two", "x": 1}'}
        s.send("plain")
        assert json.loads(s.recv(30))["route"] == "$default"
        s.send('{"action": "push"}')
        assert s.recv(30) == "pushed"
        s.send('{"action": "bad"}')
        e = json.loads(s.recv(30))
        assert e["message"] == "Internal server error"
        cid = e["connectionId"]
        m.post_to_connection(ConnectionId=cid, Data=b"from outside")
        assert s.recv(30) == "from outside" and m.get_connection(ConnectionId=cid)["ConnectedAt"]
        m.delete_connection(ConnectionId=cid)
        with pytest.raises(ConnectionClosed):
            s.recv(30)
    assert aws("sqs").receive_message(QueueUrl=out, WaitTimeSeconds=10)["Messages"][0]["Body"] == cid
    with pytest.raises(m.exceptions.GoneException):
        m.post_to_connection(ConnectionId=cid, Data=b"x")


# ---- X-Ray ----

def test_xray_api(aws):
    x = aws("xray")
    now = time.time()
    root = f"1-{int(now):08x}-{uuid.uuid4().hex[:24]}"
    seg = lambda **kw: json.dumps({"trace_id": root, "id": uuid.uuid4().hex[:16], "start_time": now - 1, "end_time": now, **kw})
    r = x.put_trace_segments(TraceSegmentDocuments=[seg(name="site", id="a" * 16, annotations={"team": "red"}, http={"response": {"status": 500}}, fault=True), seg(name="db", parent_id="a" * 16), '{"no": 1}'])
    assert len(r["UnprocessedTraceSegments"]) == 1
    span = {"StartTime": now - 60, "EndTime": now + 60}
    s = x.get_trace_summaries(**span, FilterExpression='service("site") AND fault AND annotation.team = "red"')["TraceSummaries"]
    assert [t["Id"] for t in s] == [root] and s[0]["HasFault"] and s[0]["Http"]["HttpStatus"] == 500
    assert not x.get_trace_summaries(**span, FilterExpression='annotation.team = "blue"')["TraceSummaries"]
    t = x.batch_get_traces(TraceIds=[root])["Traces"][0]
    assert {json.loads(s["Document"])["name"] for s in t["Segments"]} == {"site", "db"} and t["Duration"] == 1
    g = {n["Name"]: n for n in x.get_service_graph(**span)["Services"]}
    assert g["site"]["Edges"][0]["ReferenceId"] == g["db"]["ReferenceId"]
    assert x.get_sampling_rules()["SamplingRuleRecords"][0]["SamplingRule"]["RuleName"] == "Default"
    x.create_sampling_rule(SamplingRule={"RuleName": "r", "ResourceARN": "*", "Priority": 1, "FixedRate": 0.5, "ReservoirSize": 1, "ServiceName": "*", "ServiceType": "*", "Host": "*", "HTTPMethod": "*", "URLPath": "*", "Version": 1})
    assert x.delete_sampling_rule(RuleName="r")["SamplingRuleRecord"]["SamplingRule"]["FixedRate"] == 0.5


def test_traces_across_services(aws, fetch, tmp_path):
    """An API, a function that uses the X-Ray SDK, and the table it calls appear in one trace."""
    subprocess.run([sys.executable, "-m", "pip", "install", "-q", "--target", str(tmp_path), "--platform", "manylinux2014_aarch64" if os.uname().machine == "arm64" else "manylinux2014_x86_64", "--python-version", "3.13", "--only-binary=:all:", "aws-xray-sdk", "--no-deps", "wrapt"], check=True, stdin=subprocess.DEVNULL, timeout=90)
    (tmp_path / "app.py").write_text('''
import boto3
from aws_xray_sdk.core import patch_all, xray_recorder
patch_all()
def handler(e, c):
    with xray_recorder.in_subsegment("work") as s:
        s.put_annotation("order", 7)
        boto3.client("dynamodb").list_tables()
    return {"statusCode": 200, "body": "ok"}
''')
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w") as z:
        for p in tmp_path.rglob("*"):
            z.write(p, p.relative_to(tmp_path))
    lam = aws("lambda")
    arn = lam.create_function(FunctionName="traced", Runtime="python3.13", Handler="app.handler", Role=ROLE, Code={"ZipFile": b.getvalue()}, Timeout=20, MemorySize=256, TracingConfig={"Mode": "Active"})["FunctionArn"]
    lam.get_waiter("function_active_v2").wait(FunctionName="traced")
    r = Rest(aws)
    r.add("GET", "/go", proxy(arn))
    r.deploy(tracingEnabled=True)
    s, h, body = fetch(r.id, "/dev/go")
    assert s == 200, body
    root = h["X-Amzn-Trace-Id"].split("Root=")[1].split(";")[0]
    x = aws("xray")
    for _ in range(50):
        t = x.batch_get_traces(TraceIds=[root])["Traces"]
        docs = [json.loads(s["Document"]) for s in t[0]["Segments"]] if t else []
        if len(docs) >= 4:
            break
        time.sleep(0.1)
    by = {d.get("origin") or d["name"]: d for d in docs}
    assert by["AWS::Lambda"]["parent_id"] == by["AWS::ApiGateway::Stage"]["id"] and by["AWS::Lambda::Function"]["parent_id"] == by["AWS::Lambda"]["id"]
    assert by["work"]["parent_id"] == by["AWS::Lambda::Function"]["id"] and "dynamodb" in json.dumps(docs)
    assert x.get_trace_summaries(StartTime=time.time() - 60, EndTime=time.time() + 1, FilterExpression="annotation.order = 7")["TraceSummaries"][0]["Id"] == root
