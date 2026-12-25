"""A small sign-in provider, for tests that need tokens."""
import base64, contextlib, hashlib, http.server, json, threading, time, urllib.parse

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec, padding, rsa
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature

b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
RSA, EC = rsa.generate_private_key(65537, 2048), ec.generate_private_key(ec.SECP256R1())


@contextlib.contextmanager
def provider():
    seen, codes, life = [], {}, {"seconds": 3600}

    def token(alg="RS256", key=None, **claims):
        parts = b64(json.dumps({"alg": alg, "kid": alg}).encode()) + "." + b64(json.dumps({"iss": issuer, "sub": "ann", "aud": "app", "exp": time.time() + 60, "scope": "read", **claims}).encode())
        if alg == "ES256":
            r, s = decode_dss_signature(EC.sign(parts.encode(), ec.ECDSA(hashes.SHA256())))
            return parts + "." + b64(r.to_bytes(32, "big") + s.to_bytes(32, "big"))
        return parts + "." + b64((key or RSA).sign(parts.encode(), padding.PKCS1v15(), hashes.SHA256()))

    class H(http.server.BaseHTTPRequestHandler):
        log_message = lambda *a: None

        def send(self, body, status=200, **headers):
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            for k, v in headers.items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())

        def do_GET(self):
            path, _, q = self.path.partition("?")
            q = dict(urllib.parse.parse_qsl(q))
            if path.startswith("/.well-known/"):
                return self.send({"issuer": issuer, "jwks_uri": issuer + "/keys", "authorization_endpoint": issuer + "/authorize", "token_endpoint": issuer + "/token"})
            if path == "/keys":
                n, p = RSA.public_key().public_numbers(), EC.public_key().public_numbers()
                return self.send({"keys": [{"kid": "RS256", "kty": "RSA", "n": b64(n.n.to_bytes(256, "big")), "e": b64(n.e.to_bytes(3, "big"))},
                                           {"kid": "ES256", "kty": "EC", "crv": "P-256", "x": b64(p.x.to_bytes(32, "big")), "y": b64(p.y.to_bytes(32, "big"))}]})
            if path == "/authorize":  # the person agrees at once
                codes["c1"] = q
                back = q["redirect_uri"] + "?" + urllib.parse.urlencode({"error": "access_denied", "state": q["state"]} if q.get("deny") else {"code": "c1", "state": q["state"]})
                return self.send({}, 302, Location=back)
            self.send({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}}, 404 if "missing" in path else 200, **{"X-Extra": "more"})

        def do_POST(self):
            raw = self.rfile.read(int(self.headers.get("content-length") or 0)).decode()
            if self.path != "/token":
                return self.send({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": json.loads(raw)})
            f = dict(urllib.parse.parse_qsl(raw))
            seen.append(f)
            if f.get("client_secret") != "s3cret":
                return self.send({"error": "invalid_client"}, 401)
            if f["grant_type"] == "authorization_code":
                asked = codes.pop(f["code"], None)
                if not asked or asked["redirect_uri"] != f["redirect_uri"] or asked["code_challenge"] != b64(hashlib.sha256(f["code_verifier"].encode()).digest()):
                    return self.send({"error": "invalid_grant"}, 400)
            self.send({"access_token": f"{f['grant_type'].rsplit(':')[-1]}-{len(seen)}", "refresh_token": "again", "expires_in": life["seconds"], "token_type": "Bearer"})

    s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    issuer = f"http://localhost:{s.server_port}"
    yield type("Provider", (), {"url": issuer, "token": staticmethod(token), "seen": seen, "life": life})
    s.shutdown()
