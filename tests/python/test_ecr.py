"""Image repositories, and the registry that Docker talks to."""
import base64, hashlib, json, re, urllib.error, urllib.request

import pytest
from botocore.exceptions import ClientError
from conftest import client


@pytest.fixture(scope="module")
def ecr(endpoint):
    return client("ecr", endpoint)


def fails(code, why, call, **kw):
    with pytest.raises(ClientError, match=why) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code


def http(method, url, body=b"", **headers):
    try:
        r = urllib.request.urlopen(urllib.request.Request(url, body or None, headers, method=method))
    except urllib.error.HTTPError as e:
        r = e
    return r.status, r.headers, r.read()


def push(endpoint, repo, tag, layer):
    """What Docker does, in small."""
    def blob(data, chunks=False):
        d = "sha256:" + hashlib.sha256(data).hexdigest()
        if http("HEAD", f"{endpoint}/v2/{repo}/blobs/{d}")[0] == 200:
            return d
        status, h, _ = http("POST", f"{endpoint}/v2/{repo}/blobs/uploads/")
        assert status == 202
        at = endpoint + h["location"]
        if chunks:
            status, h, _ = http("PATCH", at, data)
            assert status == 202 and h["range"] == f"0-{len(data) - 1}"
        assert http("PUT", f"{at}?digest={d}", b"" if chunks else data)[0] == 201
        return d
    config = b'{"os": "linux"}'
    m = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json", "config": {"digest": blob(config), "size": len(config)}, "layers": [{"digest": blob(layer, True), "size": len(layer)}]}).encode()
    return http("PUT", f"{endpoint}/v2/{repo}/manifests/{tag}", m, **{"content-type": "application/vnd.oci.image.manifest.v1+json"}), m


def test_repositories(ecr):
    r = ecr.create_repository(repositoryName="team/app", imageScanningConfiguration={"scanOnPush": True}, tags=[{"Key": "a", "Value": "1"}])["repository"]
    port = ecr.meta.endpoint_url.rsplit(":")[-1]
    assert re.fullmatch(rf"(registry\.)?localhost:{port}/team/app", r["repositoryUri"]) and r["repositoryArn"] == "arn:aws:ecr:us-east-1:000000000000:repository/team/app"
    fails("RepositoryAlreadyExistsException", "already exists in the registry with id '000000000000'", ecr.create_repository, repositoryName="team/app")
    fails("InvalidParameterException", "repositoryName", ecr.create_repository, repositoryName="Bad Name")
    assert ecr.describe_repositories(repositoryNames=["team/app"])["repositories"][0]["imageScanningConfiguration"] == {"scanOnPush": True}
    fails("RepositoryNotFoundException", "'nope' does not exist", ecr.describe_repositories, repositoryNames=["nope"])
    assert ecr.put_image_tag_mutability(repositoryName="team/app", imageTagMutability="IMMUTABLE")["imageTagMutability"] == "IMMUTABLE"
    fails("RepositoryPolicyNotFoundException", "No policy", ecr.get_repository_policy, repositoryName="team/app")
    ecr.set_repository_policy(repositoryName="team/app", policyText='{"Version": "2012-10-17"}')
    assert ecr.delete_repository_policy(repositoryName="team/app")["policyText"] == '{"Version": "2012-10-17"}'
    fails("InvalidParameterException", "not valid JSON", ecr.put_lifecycle_policy, repositoryName="team/app", lifecyclePolicyText="{" + " " * 100)
    ecr.put_lifecycle_policy(repositoryName="team/app", lifecyclePolicyText=(rules := '{"rules": []}' + " " * 90))
    assert ecr.get_lifecycle_policy(repositoryName="team/app")["lifecyclePolicyText"] == rules
    ecr.tag_resource(resourceArn=r["repositoryArn"], tags=[{"Key": "b", "Value": "2"}])
    ecr.untag_resource(resourceArn=r["repositoryArn"], tagKeys=["a"])
    assert ecr.list_tags_for_resource(resourceArn=r["repositoryArn"])["tags"] == [{"Key": "b", "Value": "2"}]
    a = ecr.get_authorization_token()["authorizationData"][0]
    assert base64.b64decode(a["authorizationToken"]).startswith(b"AWS:") and a["proxyEndpoint"] == f"http://{r['repositoryUri'].split('/')[0]}"
    ecr.delete_repository(repositoryName="team/app")
    fails("RepositoryNotFoundException", "does not exist", ecr.delete_repository, repositoryName="team/app")
    fails("NotImplemented", "StartImageScan", ecr.start_image_scan, repositoryName="xx", imageId={"imageTag": "a"})


def test_a_bucket_with_the_registrys_name(s3):
    s3.create_bucket(Bucket="v22")
    s3.put_object(Bucket="v22", Key="x/manifests/a", Body=b"1")
    assert s3.get_object(Bucket="v22", Key="x/manifests/a")["Body"].read() == b"1"


def test_images(ecr, endpoint):
    assert http("GET", f"{endpoint}/v2/")[0] == 200
    (status, _, body), _ = (http("POST", f"{endpoint}/v2/none/blobs/uploads/"), 0)
    assert status == 404 and b"NAME_UNKNOWN" in body
    ecr.create_repository(repositoryName="img")
    (status, h, _), one = push(endpoint, "img", "v1", b"layer one")
    digest = "sha256:" + hashlib.sha256(one).hexdigest()
    assert status == 201 and h["docker-content-digest"] == digest
    for ref in ("v1", digest):
        status, h, body = http("GET", f"{endpoint}/v2/img/manifests/{ref}")
        assert (status, body, h["content-type"]) == (200, one, "application/vnd.oci.image.manifest.v1+json")
    layer = json.loads(one)["layers"][0]["digest"]
    assert http("GET", f"{endpoint}/v2/img/blobs/{layer}")[2] == b"layer one"
    d = ecr.describe_images(repositoryName="img")["imageDetails"][0]
    assert d["imageTags"] == ["v1"] and d["imageDigest"] == digest and d["imageSizeInBytes"] == 24
    fails("ImageNotFoundException", "does not exist within the repository with name 'img'", ecr.describe_images, repositoryName="img", imageIds=[{"imageTag": "v9"}])

    # The tag moves to a new image, and the old one stays without a name.
    push(endpoint, "img", "v1", b"layer two")
    ids = ecr.list_images(repositoryName="img")["imageIds"]
    assert len(ids) == 2 and [i["imageDigest"] for i in ids if "imageTag" not in i] == [digest]
    assert ecr.list_images(repositoryName="img", filter={"tagStatus": "TAGGED"})["imageIds"][0]["imageTag"] == "v1"
    assert ecr.batch_get_image(repositoryName="img", imageIds=[{"imageDigest": digest}, {"imageTag": "v9"}])["failures"][0]["failureCode"] == "ImageNotFound"
    ecr.put_image_tag_mutability(repositoryName="img", imageTagMutability="IMMUTABLE")
    (status, _, body), _ = push(endpoint, "img", "v1", b"layer three")
    assert status == 400 and b"cannot be overwritten" in body

    # What does not add up is refused.
    status, h, _ = http("POST", f"{endpoint}/v2/img/blobs/uploads/")
    assert http("PUT", f"{endpoint}{h['location']}?digest=sha256:{'0' * 64}", b"x")[0] == 400
    lost = json.dumps({"config": {"digest": "sha256:" + "1" * 64}, "layers": []}).encode()
    status, _, body = http("PUT", f"{endpoint}/v2/img/manifests/v2", lost)
    assert status == 400 and b"MANIFEST_BLOB_UNKNOWN" in body
    assert http("GET", f"{endpoint}/v2/img/blobs/sha256:../../../state.db")[0] == 404

    fails("RepositoryNotEmptyException", "still contains images", ecr.delete_repository, repositoryName="img")
    assert ecr.batch_delete_image(repositoryName="img", imageIds=[{"imageTag": "v1"}])["imageIds"][0]["imageTag"] == "v1"
    ecr.delete_repository(repositoryName="img", force=True)
    assert http("GET", f"{endpoint}/v2/img/manifests/v1")[0] == 404
