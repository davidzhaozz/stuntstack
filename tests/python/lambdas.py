"""Shared by the tests that run functions."""
import io, uuid, zipfile

ROLE = "arn:aws:iam::000000000000:role/fn"


def pack(files):
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w", zipfile.ZIP_DEFLATED) as z:
        for k, v in files.items():
            z.writestr(k, v)
    return b.getvalue()


def function(lam, code, **kw):
    name = kw.pop("name", None) or f"f-{uuid.uuid4().hex[:8]}"
    r = lam.create_function(**{"FunctionName": name, "Runtime": "python3.13", "Handler": "app.handler", "Role": ROLE, "Code": {"ZipFile": pack({"app.py": code})}, "Timeout": 20, **kw})
    lam.get_waiter("function_active_v2").wait(FunctionName=name)
    return r["FunctionArn"]
