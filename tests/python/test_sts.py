import pytest
from botocore.config import Config
from botocore.exceptions import ClientError
from conftest import client


def test_session_names(endpoint):
    client("iam", endpoint).create_role(RoleName="names", AssumeRolePolicyDocument='{"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": "*", "Action": "sts:AssumeRole"}]}')
    # The SDK checks lengths itself unless told not to.
    sts = client("sts", endpoint, config=Config(parameter_validation=False))
    role = "arn:aws:iam::000000000000:role/names"
    assert sts.assume_role(RoleArn=role, RoleSessionName="ann+test@x.com")["AssumedRoleUser"]["Arn"].endswith("/ann+test@x.com")
    for name, why in [("s", "greater than or equal to 2"), ("s" * 65, "less than or equal to 64"), ("a b", "regular expression")]:
        with pytest.raises(ClientError, match=why):
            sts.assume_role(RoleArn=role, RoleSessionName=name)
