import io, os, urllib.error, urllib.request

import boto3, pytest
from boto3.s3.transfer import TransferConfig
from botocore.config import Config
from botocore.exceptions import ClientError
from conftest import client


def code(e):
    return e.value.response["Error"]["Code"]


def test_round_trip(s3, bucket):
    s3.put_object(Bucket=bucket, Key="a dir/ü+&.txt", Body=b"hello", ContentType="text/plain", Metadata={"who": "me"})
    got = s3.get_object(Bucket=bucket, Key="a dir/ü+&.txt")
    assert (got["Body"].read(), got["ContentType"], got["Metadata"]) == (b"hello", "text/plain", {"who": "me"})
    # boto3 asks for URL-encoded keys and decodes them again.
    assert [c["Key"] for c in s3.list_objects_v2(Bucket=bucket)["Contents"]] == ["a dir/ü+&.txt"]
    with pytest.raises(s3.exceptions.NoSuchKey):
        s3.get_object(Bucket=bucket, Key="nope")


def test_managed_multipart_transfer(s3, bucket):
    data = os.urandom(20 << 20)
    cfg = TransferConfig(multipart_threshold=5 << 20, multipart_chunksize=5 << 20)
    s3.upload_fileobj(io.BytesIO(data), bucket, "big", Config=cfg)
    out = io.BytesIO()
    s3.download_fileobj(bucket, "big", out, Config=cfg)
    assert out.getvalue() == data
    s3.copy({"Bucket": bucket, "Key": "big"}, bucket, "copy", Config=cfg)
    assert s3.head_object(Bucket=bucket, Key="copy")["ContentLength"] == len(data)


@pytest.mark.parametrize("alg", ["CRC32", "SHA1", "SHA256"])
def test_checksums(s3, bucket, alg):
    s3.put_object(Bucket=bucket, Key="k", Body=b"data", ChecksumAlgorithm=alg)
    got = s3.get_object(Bucket=bucket, Key="k", ChecksumMode="ENABLED")
    assert got["Body"].read() == b"data" and got[f"Checksum{alg}"]
    # A stream over plain HTTP uses the aws-chunked format with a trailing checksum.
    s3.upload_fileobj(io.BytesIO(b"streamed"), bucket, "s", ExtraArgs={"ChecksumAlgorithm": alg})
    assert s3.get_object(Bucket=bucket, Key="s")["Body"].read() == b"streamed"


def test_paging_and_resource_api(s3, bucket, endpoint):
    keys = [f"p/{i:03}" for i in range(25)]
    for k in keys:
        s3.put_object(Bucket=bucket, Key=k, Body=b"")
    pages = s3.get_paginator("list_objects_v2").paginate(Bucket=bucket, PaginationConfig={"PageSize": 7})
    assert [c["Key"] for p in pages for c in p["Contents"]] == keys
    b = boto3.resource("s3", endpoint_url=endpoint, region_name="us-east-1", aws_access_key_id="t", aws_secret_access_key="t").Bucket(bucket)
    b.objects.all().delete()
    assert list(b.objects.all()) == []


def test_versions(s3, bucket):
    s3.put_bucket_versioning(Bucket=bucket, VersioningConfiguration={"Status": "Enabled"})
    first = s3.put_object(Bucket=bucket, Key="k", Body=b"1")["VersionId"]
    s3.put_object(Bucket=bucket, Key="k", Body=b"2")
    s3.delete_object(Bucket=bucket, Key="k")
    listing = s3.list_object_versions(Bucket=bucket)
    assert (len(listing["Versions"]), len(listing["DeleteMarkers"])) == (2, 1)
    assert s3.get_object(Bucket=bucket, Key="k", VersionId=first)["Body"].read() == b"1"


def test_presigned_post_is_refused_clearly_and_urls_work(s3, bucket, endpoint):
    v4 = client("s3", endpoint, config=Config(signature_version="s3v4"))
    url = v4.generate_presigned_url("put_object", Params={"Bucket": bucket, "Key": "k"}, ExpiresIn=60)
    urllib.request.urlopen(urllib.request.Request(url, data=b"via url", method="PUT"))
    url = v4.generate_presigned_url("get_object", Params={"Bucket": bucket, "Key": "k"}, ExpiresIn=60)
    assert urllib.request.urlopen(url).read() == b"via url"
    post = v4.generate_presigned_post(bucket, "k")
    with pytest.raises(urllib.error.HTTPError) as e:
        urllib.request.urlopen(post["url"], data=b"form")
    assert e.value.code == 501


@pytest.mark.parametrize("style", ["path", "virtual"])
def test_addressing_styles(endpoint, bucket, style):
    c = client("s3", endpoint.replace("127.0.0.1", "localhost"), config=Config(s3={"addressing_style": style}))
    c.put_object(Bucket=bucket, Key="k", Body=b"x")
    assert c.list_objects_v2(Bucket=bucket)["KeyCount"] == 1


def test_errors(s3, bucket):
    with pytest.raises(ClientError) as e:
        s3.get_bucket_lifecycle_configuration(Bucket=bucket)
    assert code(e) == "NoSuchLifecycleConfiguration"
    s3.put_object(Bucket=bucket, Key="k", Body=b"")
    with pytest.raises(ClientError) as e:
        s3.delete_bucket(Bucket=bucket)
    assert code(e) == "BucketNotEmpty"


def test_sts(endpoint):
    assert client("sts", endpoint).get_caller_identity()["Account"] == "000000000000"
