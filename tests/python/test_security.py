"""KMS, Secrets Manager, Parameter Store, IAM and STS through boto3."""
import base64, json

import pytest
from botocore.exceptions import ClientError
from conftest import client
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory):
    return launch(tmp_path_factory.mktemp("security"))[1]


@pytest.fixture(scope="module")
def aws(url):
    made = {}
    return lambda name: made.setdefault(name, client(name, url))


def fails(code, match, call, **kw):
    with pytest.raises(ClientError, match=match) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code


def test_kms_encrypts(aws):
    kms = aws("kms")
    key = kms.create_key(Description="d", Tags=[{"TagKey": "a", "TagValue": "b"}])["KeyMetadata"]
    kms.create_alias(AliasName="alias/app", TargetKeyId=key["KeyId"])
    ctx = {"b": "2", "a": "1"}
    c = kms.encrypt(KeyId="alias/app", Plaintext=b"hello", EncryptionContext=ctx)
    assert c["KeyId"] == key["Arn"] and b"hello" not in c["CiphertextBlob"]
    assert kms.decrypt(CiphertextBlob=c["CiphertextBlob"], EncryptionContext={"a": "1", "b": "2"})["Plaintext"] == b"hello"
    fails("InvalidCiphertextException", ": $", kms.decrypt, CiphertextBlob=c["CiphertextBlob"])
    fails("InvalidCiphertextException", ": $", kms.decrypt, CiphertextBlob=b"junk")
    # Data made before a rotation still opens.
    kms.rotate_key_on_demand(KeyId=key["KeyId"])
    assert kms.decrypt(CiphertextBlob=c["CiphertextBlob"], EncryptionContext=ctx)["Plaintext"] == b"hello"
    other = kms.create_key()["KeyMetadata"]["KeyId"]
    fails("IncorrectKeyException", "does not identify a CMK", kms.decrypt, CiphertextBlob=c["CiphertextBlob"], EncryptionContext=ctx, KeyId=other)
    moved = kms.re_encrypt(CiphertextBlob=c["CiphertextBlob"], SourceEncryptionContext=ctx, DestinationKeyId=other)
    assert kms.decrypt(CiphertextBlob=moved["CiphertextBlob"])["Plaintext"] == b"hello"
    data = kms.generate_data_key(KeyId="alias/app", KeySpec="AES_256")
    assert len(data["Plaintext"]) == 32 and kms.decrypt(CiphertextBlob=data["CiphertextBlob"])["Plaintext"] == data["Plaintext"]
    assert [a["AliasName"] for a in kms.list_aliases(KeyId=key["KeyId"])["Aliases"]] == ["alias/app"]
    assert kms.list_resource_tags(KeyId=key["KeyId"])["Tags"] == [{"TagKey": "a", "TagValue": "b"}]


def test_kms_key_states(aws):
    kms = aws("kms")
    key = kms.create_key()["KeyMetadata"]["KeyId"]
    kms.enable_key_rotation(KeyId=key)
    assert kms.get_key_rotation_status(KeyId=key)["KeyRotationEnabled"]
    kms.disable_key(KeyId=key)
    fails("DisabledException", "is disabled", kms.encrypt, KeyId=key, Plaintext=b"x")
    kms.schedule_key_deletion(KeyId=key, PendingWindowInDays=7)
    fails("KMSInvalidStateException", "pending deletion", kms.encrypt, KeyId=key, Plaintext=b"x")
    kms.cancel_key_deletion(KeyId=key)
    assert kms.describe_key(KeyId=key)["KeyMetadata"]["KeyState"] == "Disabled"
    fails("NotFoundException", "does not exist", kms.describe_key, KeyId="00000000-0000-0000-0000-000000000000")
    fails("NotFoundException", "is not found", kms.describe_key, KeyId="alias/none")


@pytest.mark.parametrize("spec,algorithm", [("RSA_2048", "RSASSA_PKCS1_V1_5_SHA_256"), ("RSA_2048", "RSASSA_PSS_SHA_512"), ("ECC_NIST_P256", "ECDSA_SHA_256"), ("ECC_NIST_P384", "ECDSA_SHA_384"), ("ECC_SECG_P256K1", "ECDSA_SHA_256")])
def test_kms_signatures_verify_outside(aws, spec, algorithm):
    kms = aws("kms")
    key = kms.create_key(KeySpec=spec, KeyUsage="SIGN_VERIFY")["KeyMetadata"]["KeyId"]
    s = kms.sign(KeyId=key, Message=b"message", SigningAlgorithm=algorithm)["Signature"]
    public = serialization.load_der_public_key(kms.get_public_key(KeyId=key)["PublicKey"])
    h = getattr(hashes, algorithm[-7:].replace("_", ""))()
    if spec.startswith("ECC"):
        public.verify(s, b"message", ec.ECDSA(h))
    else:
        public.verify(s, b"message", padding.PSS(padding.MGF1(h), h.digest_size) if "PSS" in algorithm else padding.PKCS1v15(), h)
    d = hashes.Hash(h)
    d.update(b"message")
    digest = d.finalize()
    assert kms.verify(KeyId=key, Message=digest, MessageType="DIGEST", Signature=s, SigningAlgorithm=algorithm)["SignatureValid"]
    fails("KMSInvalidSignatureException", ": $", kms.verify, KeyId=key, Message=b"other", Signature=s, SigningAlgorithm=algorithm)
    fails("InvalidKeyUsageException", "SIGN_VERIFY which is not valid", kms.encrypt, KeyId=key, Plaintext=b"x")


def test_kms_rsa_encryption_and_macs(aws):
    kms = aws("kms")
    key = kms.create_key(KeySpec="RSA_2048", KeyUsage="ENCRYPT_DECRYPT")["KeyMetadata"]["KeyId"]
    public = serialization.load_der_public_key(kms.get_public_key(KeyId=key)["PublicKey"])
    c = public.encrypt(b"from outside", padding.OAEP(padding.MGF1(hashes.SHA256()), hashes.SHA256(), None))
    assert kms.decrypt(KeyId=key, CiphertextBlob=c, EncryptionAlgorithm="RSAES_OAEP_SHA_256")["Plaintext"] == b"from outside"
    mac = kms.create_key(KeySpec="HMAC_256", KeyUsage="GENERATE_VERIFY_MAC")["KeyMetadata"]["KeyId"]
    m = kms.generate_mac(KeyId=mac, Message=b"m", MacAlgorithm="HMAC_SHA_256")["Mac"]
    assert kms.verify_mac(KeyId=mac, Message=b"m", Mac=m, MacAlgorithm="HMAC_SHA_256")["MacValid"]
    fails("KMSInvalidMacException", ": $", kms.verify_mac, KeyId=mac, Message=b"x", Mac=m, MacAlgorithm="HMAC_SHA_256")


def test_secrets(aws):
    sm = aws("secretsmanager")
    made = sm.create_secret(Name="app/db", SecretString='{"p": 1}', Tags=[{"Key": "team", "Value": "x"}])
    fails("ResourceExistsException", "already exists", sm.create_secret, Name="app/db", SecretString="x")
    v2 = sm.put_secret_value(SecretId="app/db", SecretString="two")["VersionId"]
    for id in ("app/db", made["ARN"], made["ARN"][:-7]):
        assert sm.get_secret_value(SecretId=id)["SecretString"] == "two"
    assert sm.get_secret_value(SecretId="app/db", VersionStage="AWSPREVIOUS")["VersionId"] == made["VersionId"]
    assert sm.describe_secret(SecretId="app/db")["VersionIdsToStages"] == {made["VersionId"]: ["AWSPREVIOUS"], v2: ["AWSCURRENT"]}
    # The steps a rotation function takes.
    v3 = sm.put_secret_value(SecretId="app/db", SecretString="three", VersionStages=["AWSPENDING"])["VersionId"]
    assert sm.get_secret_value(SecretId="app/db")["SecretString"] == "two"
    sm.update_secret_version_stage(SecretId="app/db", VersionStage="AWSCURRENT", MoveToVersionId=v3, RemoveFromVersionId=v2)
    assert sm.get_secret_value(SecretId="app/db")["SecretString"] == "three"
    assert sm.get_secret_value(SecretId="app/db", VersionStage="AWSPREVIOUS")["SecretString"] == "two"
    sm.create_secret(Name="binary", SecretBinary=b"\x00\xff")
    assert sm.get_secret_value(SecretId="binary")["SecretBinary"] == b"\x00\xff"
    assert [s["Name"] for s in sm.list_secrets(Filters=[{"Key": "tag-value", "Values": ["x"]}])["SecretList"]] == ["app/db"]
    batch = sm.batch_get_secret_value(SecretIdList=["app/db", "nope"])
    assert batch["SecretValues"][0]["SecretString"] == "three" and batch["Errors"][0]["ErrorCode"] == "ResourceNotFoundException"
    sm.delete_secret(SecretId="app/db")
    fails("InvalidRequestException", "marked for deletion", sm.get_secret_value, SecretId="app/db")
    sm.restore_secret(SecretId="app/db")
    sm.delete_secret(SecretId="app/db", ForceDeleteWithoutRecovery=True)
    fails("ResourceNotFoundException", "can't find the specified secret", sm.get_secret_value, SecretId="app/db")
    p = sm.get_random_password(PasswordLength=20, ExcludePunctuation=True)["RandomPassword"]
    assert len(p) == 20 and p.isalnum()


def test_parameters(aws):
    ssm = aws("ssm")
    ssm.put_parameter(Name="/app/url", Value="a", Type="String", Description="d")
    fails("ParameterAlreadyExists", "already exists", ssm.put_parameter, Name="/app/url", Value="b")
    assert ssm.put_parameter(Name="/app/url", Value="b", Overwrite=True)["Version"] == 2
    ssm.put_parameter(Name="/app/db/password", Value="secret", Type="SecureString")
    get = lambda n, **kw: ssm.get_parameter(Name=n, **kw)["Parameter"]["Value"]
    assert (get("/app/url"), get("/app/url:1")) == ("b", "a")
    assert get("/app/db/password", WithDecryption=True) == "secret" and get("/app/db/password") != "secret"
    ssm.label_parameter_version(Name="/app/url", ParameterVersion=1, Labels=["old"])
    assert get("/app/url:old") == "a" and get(ssm.get_parameter(Name="/app/url")["Parameter"]["ARN"]) == "b"
    names = lambda **kw: [p["Name"] for p in ssm.get_parameters_by_path(Path="/app", **kw)["Parameters"]]
    assert names() == ["/app/url"] and names(Recursive=True) == ["/app/db/password", "/app/url"]
    r = ssm.get_parameters(Names=["/app/url", "/none"])
    assert len(r["Parameters"]) == 1 and r["InvalidParameters"] == ["/none"]
    assert [(h["Value"], h["Labels"]) for h in ssm.get_parameter_history(Name="/app/url")["Parameters"]] == [("a", ["old"]), ("b", [])]
    assert len(ssm.describe_parameters(ParameterFilters=[{"Key": "Type", "Values": ["SecureString"]}])["Parameters"]) == 1
    fails("ParameterNotFound", "Parameter /none not found", ssm.get_parameter, Name="/none")
    fails("ParameterVersionNotFound", "could not find version 9", ssm.get_parameter, Name="/app/url:9")
    fails("ParameterPatternMismatchException", "against allowedPattern", ssm.put_parameter, Name="n", Value="x", Type="String", AllowedPattern="^\\d+$")
    aws("secretsmanager").create_secret(Name="linked", SecretString="s")
    assert get("/aws/reference/secretsmanager/linked", WithDecryption=True) == "s"
    for i in range(12):
        ssm.put_parameter(Name=f"/many/{i:02}", Value="v", Type="String")
    assert len([p for page in ssm.get_paginator("get_parameters_by_path").paginate(Path="/many") for p in page["Parameters"]]) == 12


TRUST = {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "lambda.amazonaws.com"}, "Action": "sts:AssumeRole"}]}
READ = {"Version": "2012-10-17", "Statement": {"Effect": "Allow", "Action": "s3:Get*", "Resource": "*"}}


def test_iam(aws):
    iam = aws("iam")
    role = iam.create_role(RoleName="worker", AssumeRolePolicyDocument=json.dumps(TRUST), Tags=[{"Key": "a", "Value": "é"}])["Role"]
    assert role["AssumeRolePolicyDocument"] == TRUST and role["Arn"] == "arn:aws:iam::000000000000:role/worker"
    fails("EntityAlreadyExists", "already exists", iam.create_role, RoleName="Worker", AssumeRolePolicyDocument=json.dumps(TRUST))
    fails("MalformedPolicyDocument", "invalid Json", iam.create_role, RoleName="x", AssumeRolePolicyDocument="{")
    p = iam.create_policy(PolicyName="read", PolicyDocument=json.dumps(READ))["Policy"]["Arn"]
    iam.attach_role_policy(RoleName="worker", PolicyArn=p)
    iam.attach_role_policy(RoleName="worker", PolicyArn="arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole")
    assert {x["PolicyName"] for x in iam.list_attached_role_policies(RoleName="worker")["AttachedPolicies"]} == {"read", "AWSLambdaBasicExecutionRole"}
    assert iam.get_policy(PolicyArn=p)["Policy"]["AttachmentCount"] == 1
    iam.create_policy_version(PolicyArn=p, PolicyDocument=json.dumps(READ), SetAsDefault=True)
    assert [(v["VersionId"], v["IsDefaultVersion"]) for v in iam.list_policy_versions(PolicyArn=p)["Versions"]] == [("v2", True), ("v1", False)]
    assert iam.get_policy_version(PolicyArn=p, VersionId="v2")["PolicyVersion"]["Document"] == READ
    iam.put_role_policy(RoleName="worker", PolicyName="inline", PolicyDocument=json.dumps(READ))
    assert iam.get_role_policy(RoleName="worker", PolicyName="inline")["PolicyDocument"] == READ
    fails("DeleteConflict", "detach all policies", iam.delete_role, RoleName="worker")
    fails("NoSuchEntity", "cannot be found", iam.get_role, RoleName="none")
    iam.create_group(GroupName="devs")
    iam.create_user(UserName="ann")
    iam.add_user_to_group(GroupName="devs", UserName="ann")
    assert [u["UserName"] for u in iam.get_group(GroupName="devs")["Users"]] == ["ann"]
    assert iam.list_role_tags(RoleName="worker")["Tags"] == [{"Key": "a", "Value": "é"}]
    assert "worker" in [r["RoleName"] for r in iam.list_roles()["Roles"]]
    iam.get_waiter("role_exists").wait(RoleName="worker")


def test_signing_in(aws, url):
    import boto3
    sts, iam = aws("sts"), aws("iam")
    session = lambda c: boto3.Session(c["AccessKeyId"], c["SecretAccessKey"], c.get("SessionToken"), "us-east-1")
    who = lambda c: session(c).client("sts", endpoint_url=url).get_caller_identity()
    assert sts.get_caller_identity()["Arn"].endswith(":root")
    iam.create_user(UserName="bob")
    key = iam.create_access_key(UserName="bob")["AccessKey"]
    assert who(key)["Arn"] == "arn:aws:iam::000000000000:user/bob"
    # A role in another account: its credentials see that account's data.
    other = boto3.client("iam", endpoint_url=url, region_name="us-east-1", aws_access_key_id="123456789012", aws_secret_access_key="x")
    arn = other.create_role(RoleName="far", AssumeRolePolicyDocument=json.dumps(TRUST))["Role"]["Arn"]
    c = sts.assume_role(RoleArn=arn, RoleSessionName="me")
    assert c["AssumedRoleUser"]["Arn"] == "arn:aws:sts::123456789012:assumed-role/far/me"
    assert who(c["Credentials"])["Arn"] == c["AssumedRoleUser"]["Arn"] and who(c["Credentials"])["Account"] == "123456789012"
    session(c["Credentials"]).client("sqs", endpoint_url=url).create_queue(QueueName="theirs")
    assert "QueueUrls" not in client("sqs", url).list_queues(QueueNamePrefix="theirs")
    fails("AccessDenied", "does not exist here", sts.assume_role, RoleArn="arn:aws:iam::000000000000:role/none", RoleSessionName="me")
    fails("ValidationError", "exceeds the MaxSessionDuration", sts.assume_role, RoleArn=arn, RoleSessionName="me", DurationSeconds=7200)
    jwt = "e30." + base64.urlsafe_b64encode(b'{"sub": "pod", "aud": "sts", "iss": "local"}').decode().rstrip("=") + ".x"
    web = sts.assume_role_with_web_identity(RoleArn=arn, RoleSessionName="me", WebIdentityToken=jwt)
    assert web["SubjectFromWebIdentityToken"] == "pod" and who(web["Credentials"])["Account"] == "123456789012"


def test_the_example_data(launch, tmp_path):
    from conftest import ROOT
    for _ in range(2):  # The second start finds everything already there.
        process, url = launch(tmp_path, "--seed", ROOT / "seed/seed.json")
        assert "local-only" in client("secretsmanager", url).get_secret_value(SecretId="my-app/database")["SecretString"]
        assert client("ssm", url).get_parameter(Name="/my-app/log-level")["Parameter"]["Value"] == "debug"
        assert client("sts", url).assume_role(RoleArn="arn:aws:iam::000000000000:role/my-app-role", RoleSessionName="dev")["Credentials"]
        process.kill(), process.wait()
