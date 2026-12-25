//! Key Management Service, with real cryptography. Keys are kept in the local database.
use crate::{Scope, awsjson, error::{AwsError, Result}, kv::Kv, util::now_ms};
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    digest::{self, Digest},
    encoding::{AsDer, PublicKeyX509Der},
    hmac, rand,
    rsa::{self, KeySize, OaepAlgorithm, OaepPrivateDecryptingKey, OaepPublicEncryptingKey, PrivateDecryptingKey},
    signature::{self as sig, EcdsaKeyPair, EcdsaSigningAlgorithm, KeyPair, RsaKeyPair, UnparsedPublicKey, VerificationAlgorithm},
};
use axum::{body::Body, http::{Request, Response}};
use base64::{Engine, prelude::BASE64_STANDARD as B64};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::{Arc, Mutex}};

const KEY: &str = "kms-key";
const ALIAS: &str = "kms-alias";
const DAY: i64 = 86_400_000;

pub struct Kms {
    kv: Arc<Kv>,
    lock: Mutex<()>,
}

fn error(code: &'static str, m: impl Into<String>) -> AwsError {
    AwsError::new(400, code, m)
}
fn bad(m: impl Into<String>) -> AwsError {
    error("ValidationException", m)
}
fn broken<E>(_: E) -> AwsError {
    AwsError::new(500, "KMSInternalException", "The cryptographic operation failed")
}
fn need<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("{k} must be given")))
}
fn bytes(v: &Value, k: &str) -> Result<Vec<u8>> {
    B64.decode(need(v, k)?).map_err(|_| bad(format!("{k} is not valid base64")))
}
fn random(n: usize) -> Result<Vec<u8>> {
    let mut b = vec![0; n];
    rand::fill(&mut b).map_err(broken)?;
    Ok(b)
}

/// The encryption context, in one agreed order.
fn context(v: &Value) -> Vec<u8> {
    let sorted: BTreeMap<_, _> = v.as_object().into_iter().flatten().map(|(k, v)| (k, v.as_str().unwrap_or(""))).collect();
    serde_json::to_vec(&sorted).unwrap()
}

fn algorithms(k: &Value) -> (&'static str, &'static [&'static str]) {
    let signs = k["usage"] == "SIGN_VERIFY";
    match k["spec"].as_str().unwrap_or("") {
        "SYMMETRIC_DEFAULT" => ("EncryptionAlgorithms", &["SYMMETRIC_DEFAULT"]),
        s if s.starts_with("RSA") && !signs => ("EncryptionAlgorithms", &["RSAES_OAEP_SHA_1", "RSAES_OAEP_SHA_256"]),
        s if s.starts_with("RSA") => ("SigningAlgorithms", &["RSASSA_PKCS1_V1_5_SHA_256", "RSASSA_PKCS1_V1_5_SHA_384", "RSASSA_PKCS1_V1_5_SHA_512", "RSASSA_PSS_SHA_256", "RSASSA_PSS_SHA_384", "RSASSA_PSS_SHA_512"]),
        "ECC_NIST_P256" | "ECC_SECG_P256K1" => ("SigningAlgorithms", &["ECDSA_SHA_256"]),
        "ECC_NIST_P384" => ("SigningAlgorithms", &["ECDSA_SHA_384"]),
        "ECC_NIST_P521" => ("SigningAlgorithms", &["ECDSA_SHA_512"]),
        "HMAC_224" => ("MacAlgorithms", &["HMAC_SHA_224"]),
        "HMAC_256" => ("MacAlgorithms", &["HMAC_SHA_256"]),
        "HMAC_384" => ("MacAlgorithms", &["HMAC_SHA_384"]),
        _ => ("MacAlgorithms", &["HMAC_SHA_512"]),
    }
}

fn curve(spec: &str) -> &'static EcdsaSigningAlgorithm {
    match spec {
        "ECC_NIST_P384" => &sig::ECDSA_P384_SHA384_ASN1_SIGNING,
        "ECC_NIST_P521" => &sig::ECDSA_P521_SHA512_ASN1_SIGNING,
        "ECC_SECG_P256K1" => &sig::ECDSA_P256K1_SHA256_ASN1_SIGNING,
        _ => &sig::ECDSA_P256_SHA256_ASN1_SIGNING,
    }
}

fn generate(spec: &str) -> Result<Vec<u8>> {
    Ok(match spec {
        "SYMMETRIC_DEFAULT" | "HMAC_256" => random(32)?,
        "HMAC_224" => random(28)?,
        "HMAC_384" => random(48)?,
        "HMAC_512" => random(64)?,
        "RSA_2048" | "RSA_3072" | "RSA_4096" => {
            let size = match spec { "RSA_2048" => KeySize::Rsa2048, "RSA_3072" => KeySize::Rsa3072, _ => KeySize::Rsa4096 };
            let k = rsa::KeyPair::generate(size).map_err(broken)?;
            AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&k).map_err(broken)?.as_ref().to_vec()
        }
        "ECC_NIST_P256" | "ECC_NIST_P384" | "ECC_NIST_P521" | "ECC_SECG_P256K1" => EcdsaKeyPair::generate(curve(spec)).map_err(broken)?.to_pkcs8v1().map_err(broken)?.as_ref().to_vec(),
        "SM2" | "ECC_NIST_EDWARDS25519" | "ML_DSA_44" | "ML_DSA_65" | "ML_DSA_87" => return Err(AwsError::not_implemented(format!("The KMS key type {spec}"))),
        _ => return Err(bad(format!("KeySpec {spec} is not valid"))),
    })
}

fn material(k: &Value, version: usize) -> Result<Vec<u8>> {
    k["material"][version].as_str().and_then(|m| B64.decode(m).ok()).ok_or_else(|| error("InvalidCiphertextException", ""))
}

fn oaep(name: &str) -> &'static OaepAlgorithm {
    if name == "RSAES_OAEP_SHA_1" { &rsa::OAEP_SHA1_MGF1SHA1 } else { &rsa::OAEP_SHA256_MGF1SHA256 }
}

/// The digest to sign, from a whole message or from one already made.
fn message_digest(input: &Value, algorithm: &str) -> Result<Digest> {
    let a = if algorithm.ends_with("256") { &digest::SHA256 } else if algorithm.ends_with("384") { &digest::SHA384 } else { &digest::SHA512 };
    let m = bytes(input, "Message")?;
    match input["MessageType"].as_str().unwrap_or("RAW") {
        "RAW" if m.len() > 4096 => Err(bad("1 validation error detected: Value at 'message' failed to satisfy constraint: Member must have length less than or equal to 4096")),
        "RAW" => Ok(digest::digest(a, &m)),
        "DIGEST" => Digest::import_less_safe(&m, a).map_err(|_| bad(format!("Digest is invalid length for algorithm {algorithm}."))),
        other => Err(AwsError::not_implemented(format!("The KMS message type {other}"))),
    }
}

fn sign(k: &Value, algorithm: &str, d: &Digest) -> Result<Vec<u8>> {
    let der = material(k, 0)?;
    let spec = k["spec"].as_str().unwrap_or("");
    if spec.starts_with("ECC") {
        return Ok(EcdsaKeyPair::from_pkcs8(curve(spec), &der).map_err(broken)?.sign_digest(d).map_err(broken)?.as_ref().to_vec());
    }
    let pair = RsaKeyPair::from_pkcs8(&der).map_err(broken)?;
    let padding: &dyn sig::RsaEncoding = match algorithm {
        "RSASSA_PKCS1_V1_5_SHA_256" => &sig::RSA_PKCS1_SHA256,
        "RSASSA_PKCS1_V1_5_SHA_384" => &sig::RSA_PKCS1_SHA384,
        "RSASSA_PKCS1_V1_5_SHA_512" => &sig::RSA_PKCS1_SHA512,
        "RSASSA_PSS_SHA_256" => &sig::RSA_PSS_SHA256,
        "RSASSA_PSS_SHA_384" => &sig::RSA_PSS_SHA384,
        _ => &sig::RSA_PSS_SHA512,
    };
    let mut out = vec![0; pair.public_modulus_len()];
    pair.sign_digest(padding, d, &mut out).map_err(broken)?;
    Ok(out)
}

fn verify(k: &Value, algorithm: &str, d: &Digest, signature: &[u8]) -> Result<bool> {
    let der = material(k, 0)?;
    let spec = k["spec"].as_str().unwrap_or("");
    let (public, a): (Vec<u8>, &'static dyn VerificationAlgorithm) = if spec.starts_with("ECC") {
        (EcdsaKeyPair::from_pkcs8(curve(spec), &der).map_err(broken)?.public_key().as_ref().to_vec(), match spec {
            "ECC_NIST_P384" => &sig::ECDSA_P384_SHA384_ASN1,
            "ECC_NIST_P521" => &sig::ECDSA_P521_SHA512_ASN1,
            "ECC_SECG_P256K1" => &sig::ECDSA_P256K1_SHA256_ASN1,
            _ => &sig::ECDSA_P256_SHA256_ASN1,
        })
    } else {
        (RsaKeyPair::from_pkcs8(&der).map_err(broken)?.public_key().as_ref().to_vec(), match algorithm {
            "RSASSA_PKCS1_V1_5_SHA_256" => &sig::RSA_PKCS1_2048_8192_SHA256,
            "RSASSA_PKCS1_V1_5_SHA_384" => &sig::RSA_PKCS1_2048_8192_SHA384,
            "RSASSA_PKCS1_V1_5_SHA_512" => &sig::RSA_PKCS1_2048_8192_SHA512,
            "RSASSA_PSS_SHA_256" => &sig::RSA_PSS_2048_8192_SHA256,
            "RSASSA_PSS_SHA_384" => &sig::RSA_PSS_2048_8192_SHA384,
            _ => &sig::RSA_PSS_2048_8192_SHA512,
        })
    };
    Ok(UnparsedPublicKey::new(a, public).verify_digest(d, signature).is_ok())
}

/// The public half of a key pair, as a DER document.
fn public_der(k: &Value) -> Result<Vec<u8>> {
    let der = material(k, 0)?;
    let spec = k["spec"].as_str().unwrap_or("");
    let x: PublicKeyX509Der = if spec.starts_with("ECC") {
        EcdsaKeyPair::from_pkcs8(curve(spec), &der).map_err(broken)?.public_key().as_der().map_err(broken)?
    } else {
        RsaKeyPair::from_pkcs8(&der).map_err(broken)?.public_key().as_der().map_err(broken)?
    };
    Ok(x.as_ref().to_vec())
}

fn hmac_key(k: &Value) -> Result<hmac::Key> {
    let a = match k["spec"].as_str().unwrap_or("") {
        "HMAC_224" => hmac::HMAC_SHA224,
        "HMAC_256" => hmac::HMAC_SHA256,
        "HMAC_384" => hmac::HMAC_SHA384,
        _ => hmac::HMAC_SHA512,
    };
    Ok(hmac::Key::new(a, &material(k, 0)?))
}

/// Encrypted data starts with the key's ID and version, so decrypting needs no key name.
fn seal(k: &Value, plain: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    let version = k["material"].as_array().map_or(0, Vec::len) - 1;
    let id = uuid::Uuid::parse_str(k["id"].as_str().unwrap_or("").trim_start_matches("mrk-")).map_err(broken)?;
    let nonce = random(NONCE_LEN)?;
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &material(k, version)?).map_err(broken)?);
    let mut data = plain.to_vec();
    key.seal_in_place_append_tag(Nonce::try_assume_unique_for_key(&nonce).map_err(broken)?, Aad::from(aad), &mut data).map_err(broken)?;
    Ok([&[1u8][..], id.as_bytes(), &(version as u16).to_be_bytes(), &nonce, &data].concat())
}

impl Kms {
    pub fn new(kv: Arc<Kv>) -> Arc<Kms> {
        Arc::new(Kms { kv, lock: Mutex::default() })
    }

    pub async fn handle(&self, req: Request<Body>, scope: &Scope) -> Response<Body> {
        let r = match awsjson::read(req, 1 << 20).await {
            // Making RSA keys takes a moment.
            Ok((op, input)) => tokio::task::block_in_place(|| self.call(&op, &input, scope)),
            Err(e) => Err(e),
        };
        r.map_or_else(|e| e.json_response(), |v| awsjson::reply(&v))
    }

    fn arn(scope: &Scope, rest: &str) -> String {
        format!("arn:aws:kms:{}:{}:{rest}", scope.region, scope.account())
    }

    /// Finds a key by ID, ARN, alias or alias ARN.
    fn find(&self, id: &str, scope: &Scope) -> Result<Value> {
        let arn = if id.starts_with("arn:") { id.to_string() } else if id.starts_with("alias/") { Self::arn(scope, id) } else { Self::arn(scope, &format!("key/{id}")) };
        if let Some((_, name)) = arn.split_once(":alias/") {
            if let Some(a) = self.kv.get(ALIAS, &arn)? {
                return self.find(a["TargetKeyId"].as_str().unwrap_or(""), scope);
            }
            // Keys that AWS manages appear when a service first uses them.
            if let Some(service) = name.strip_prefix("aws/") && matches!(service, "secretsmanager" | "ssm" | "s3" | "sqs" | "sns" | "dynamodb" | "lambda") {
                let k = self.create(&json!({"Description": format!("Default key that protects my {service} data when no other key is defined")}), scope, "AWS")?;
                self.kv.put(ALIAS, &arn, &json!({"AliasName": format!("alias/{name}"), "AliasArn": arn, "TargetKeyId": k["id"], "at": now_ms()}))?;
                return Ok(k);
            }
            return Err(error("NotFoundException", format!("Alias {arn} is not found.")));
        }
        let k = self.kv.get(KEY, &arn)?.ok_or_else(|| error("NotFoundException", format!("Key '{arn}' does not exist")))?;
        // Keys disappear once their waiting period is over.
        if k["deletion"].as_i64().is_some_and(|at| at < now_ms()) {
            self.kv.delete(KEY, &arn)?;
            for a in self.kv.list(ALIAS)?.iter().filter(|a| a["TargetKeyId"] == k["id"]) {
                self.kv.delete(ALIAS, a["AliasArn"].as_str().unwrap_or(""))?;
            }
            return Err(error("NotFoundException", format!("Key '{arn}' does not exist")));
        }
        Ok(k)
    }

    /// A key that is ready for this kind of work.
    fn usable(&self, id: &str, usage: &str, scope: &Scope) -> Result<Value> {
        let k = self.find(id, scope)?;
        let arn = k["arn"].as_str().unwrap_or("");
        if !k["deletion"].is_null() {
            return Err(error("KMSInvalidStateException", format!("{arn} is pending deletion.")));
        }
        if k["enabled"] != true {
            return Err(error("DisabledException", format!("{arn} is disabled.")));
        }
        if k["usage"] != usage {
            return Err(error("InvalidKeyUsageException", format!("{arn} key usage is {} which is not valid for this operation.", k["usage"].as_str().unwrap_or(""))));
        }
        Ok(k)
    }

    fn save(&self, k: &Value) -> Result<()> {
        self.kv.put(KEY, k["arn"].as_str().unwrap_or(""), k)
    }

    fn create(&self, input: &Value, scope: &Scope, manager: &str) -> Result<Value> {
        if input["Origin"].as_str().is_some_and(|o| o != "AWS_KMS") {
            return Err(AwsError::not_implemented("Importing key material into KMS"));
        }
        let spec = input["KeySpec"].as_str().or(input["CustomerMasterKeySpec"].as_str()).unwrap_or("SYMMETRIC_DEFAULT");
        let usage = input["KeyUsage"].as_str().unwrap_or("ENCRYPT_DECRYPT");
        let fits = match spec {
            "SYMMETRIC_DEFAULT" => usage == "ENCRYPT_DECRYPT",
            s if s.starts_with("RSA") => matches!(usage, "ENCRYPT_DECRYPT" | "SIGN_VERIFY"),
            s if s.starts_with("HMAC") => usage == "GENERATE_VERIFY_MAC",
            _ if usage == "KEY_AGREEMENT" => return Err(AwsError::not_implemented("KMS key agreement")),
            _ => usage == "SIGN_VERIFY",
        };
        if !fits {
            return Err(bad(format!("KeyUsage {usage} is not compatible with KeySpec {spec}")));
        }
        let multi = input["MultiRegion"] == true;
        let id = if multi { format!("mrk-{}", uuid::Uuid::new_v4().simple()) } else { uuid::Uuid::new_v4().to_string() };
        let policy = json!({"Version": "2012-10-17", "Id": "key-default-1", "Statement": [{"Sid": "Enable IAM User Permissions", "Effect": "Allow", "Principal": {"AWS": format!("arn:aws:iam::{}:root", scope.account())}, "Action": "kms:*", "Resource": "*"}]});
        let k = json!({
            "id": id, "arn": Self::arn(scope, &format!("key/{id}")), "spec": spec, "usage": usage, "description": input["Description"].as_str().unwrap_or(""), "enabled": true, "created": now_ms(), "deletion": null,
            "policy": input["Policy"].as_str().map_or(policy.to_string(), String::from), "tags": input["Tags"].as_array().cloned().unwrap_or_default(), "rotation": null, "multi": multi, "manager": manager,
            "material": [B64.encode(generate(spec)?)]
        });
        self.save(&k)?;
        Ok(k)
    }

    fn metadata(k: &Value, scope: &Scope) -> Value {
        let (kind, list) = algorithms(k);
        let state = if !k["deletion"].is_null() { "PendingDeletion" } else if k["enabled"] == true { "Enabled" } else { "Disabled" };
        let mut m = json!({
            "AWSAccountId": scope.account(), "KeyId": k["id"], "Arn": k["arn"], "CreationDate": k["created"].as_i64().unwrap_or(0) as f64 / 1000.0, "Enabled": state == "Enabled", "Description": k["description"], "KeyUsage": k["usage"],
            "KeyState": state, "Origin": "AWS_KMS", "KeyManager": k["manager"], "CustomerMasterKeySpec": k["spec"], "KeySpec": k["spec"], "MultiRegion": k["multi"]
        });
        m[kind] = json!(list);
        if let Some(at) = k["deletion"].as_i64() {
            m["DeletionDate"] = json!(at / 1000);
        }
        if k["multi"] == true {
            m["MultiRegionConfiguration"] = json!({"MultiRegionKeyType": "PRIMARY", "PrimaryKey": {"Arn": k["arn"], "Region": scope.region}, "ReplicaKeys": []});
        }
        m
    }

    /// Encrypts for another service here, returning the key's ARN and the data.
    pub fn encrypt_for(&self, key: &str, plain: &[u8], aad: &Value, scope: &Scope) -> Result<(String, String)> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let k = self.usable(key, "ENCRYPT_DECRYPT", scope)?;
        if k["spec"] != "SYMMETRIC_DEFAULT" {
            return Err(error("InvalidKeyUsageException", "Only symmetric encryption keys can be used here"));
        }
        Ok((k["arn"].as_str().unwrap_or("").into(), B64.encode(seal(&k, plain, &context(aad))?)))
    }

    pub fn decrypt_for(&self, data: &str, aad: &Value, scope: &Scope) -> Result<Vec<u8>> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self.open(&B64.decode(data).unwrap_or_default(), None, &context(aad), scope)?.1)
    }

    fn open(&self, data: &[u8], wanted: Option<&Value>, aad: &[u8], scope: &Scope) -> Result<(Value, Vec<u8>)> {
        let invalid = || error("InvalidCiphertextException", "");
        if data.len() < 19 + NONCE_LEN || data[0] != 1 {
            return Err(invalid());
        }
        let id = uuid::Uuid::from_slice(&data[1..17]).map_err(|_| invalid())?;
        let named = |id: String| self.kv.get(KEY, &Self::arn(scope, &format!("key/{id}")));
        let found = match named(id.to_string())? {
            None => named(format!("mrk-{}", id.simple()))?,
            k => k,
        };
        let k = self.usable(found.ok_or_else(invalid)?["arn"].as_str().unwrap_or(""), "ENCRYPT_DECRYPT", scope)?;
        if wanted.is_some_and(|w| w["arn"] != k["arn"]) {
            return Err(error("IncorrectKeyException", "The key ID in the request does not identify a CMK that can perform this operation."));
        }
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &material(&k, u16::from_be_bytes([data[17], data[18]]) as usize)?).map_err(broken)?);
        let mut body = data[19 + NONCE_LEN..].to_vec();
        let n = key.open_in_place(Nonce::try_assume_unique_for_key(&data[19..19 + NONCE_LEN]).map_err(broken)?, Aad::from(aad), &mut body).map_err(|_| invalid())?.len();
        body.truncate(n);
        Ok((k, body))
    }

    fn encrypt(&self, k: &Value, algorithm: &str, plain: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        allowed(k, algorithm)?;
        if algorithm == "SYMMETRIC_DEFAULT" {
            return seal(k, plain, aad);
        }
        let private = PrivateDecryptingKey::from_pkcs8(&material(k, 0)?).map_err(broken)?;
        let key = OaepPublicEncryptingKey::new(private.public_key()).map_err(broken)?;
        if plain.len() > key.max_plaintext_size(oaep(algorithm)) {
            return Err(bad(format!("Algorithm {algorithm} and key spec {} cannot encrypt data larger than {} bytes.", k["spec"].as_str().unwrap_or(""), key.max_plaintext_size(oaep(algorithm)))));
        }
        let mut out = vec![0; key.ciphertext_size()];
        Ok(key.encrypt(oaep(algorithm), plain, &mut out, None).map_err(broken)?.to_vec())
    }

    fn decrypt(&self, data: &[u8], key: &Value, algorithm: &str, aad: &[u8], scope: &Scope) -> Result<(Value, Vec<u8>)> {
        let wanted = key.as_str().map(|id| self.usable(id, "ENCRYPT_DECRYPT", scope)).transpose()?;
        if algorithm == "SYMMETRIC_DEFAULT" {
            if let Some(w) = &wanted {
                allowed(w, algorithm)?;
            }
            return self.open(data, wanted.as_ref(), aad, scope);
        }
        let k = wanted.ok_or_else(|| bad("A KeyId is needed to decrypt with an asymmetric key"))?;
        allowed(&k, algorithm)?;
        let private = OaepPrivateDecryptingKey::new(PrivateDecryptingKey::from_pkcs8(&material(&k, 0)?).map_err(broken)?).map_err(broken)?;
        let mut out = vec![0; private.min_output_size()];
        let plain = private.decrypt(oaep(algorithm), data, &mut out, None).map_err(|_| error("InvalidCiphertextException", ""))?.to_vec();
        Ok((k, plain))
    }

    fn call(&self, op: &str, input: &Value, scope: &Scope) -> Result<Value> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        for k in ["Recipient", "CustomKeyStoreId", "XksKeyId"] {
            if !input[k].is_null() {
                return Err(AwsError::not_implemented(format!("The KMS setting {k}")));
            }
        }
        if input["DryRun"] == true {
            return Err(AwsError::not_implemented("KMS DryRun"));
        }
        let key = || self.find(need(input, "KeyId")?, scope);
        let own = || -> Result<Value> {
            let k = key()?;
            if k["manager"] == "AWS" {
                return Err(error("AccessDeniedException", "This key is managed by AWS and cannot be changed"));
            }
            Ok(k)
        };
        match op {
            "CreateKey" => Ok(json!({"KeyMetadata": Self::metadata(&self.create(input, scope, "CUSTOMER")?, scope)})),
            "DescribeKey" => Ok(json!({"KeyMetadata": Self::metadata(&key()?, scope)})),
            "ListKeys" => {
                let prefix = Self::arn(scope, "key/");
                let all: Vec<_> = self.kv.list(KEY)?.iter().filter(|k| k["arn"].as_str().unwrap_or("").starts_with(&prefix)).map(|k| json!({"KeyId": k["id"], "KeyArn": k["arn"]})).collect();
                page("Keys", all, input)
            }
            "ListAliases" => {
                let prefix = Self::arn(scope, "alias/");
                let target = if input["KeyId"].is_null() { Value::Null } else { key()?["id"].clone() };
                let all: Vec<_> = self.kv.list(ALIAS)?.into_iter().filter(|a| a["AliasArn"].as_str().unwrap_or("").starts_with(&prefix) && (target.is_null() || a["TargetKeyId"] == target)).map(|mut a| {
                    a["CreationDate"] = json!(a["at"].as_i64().unwrap_or(0) as f64 / 1000.0);
                    a["LastUpdatedDate"] = a["CreationDate"].clone();
                    a.as_object_mut().unwrap().remove("at");
                    a
                }).collect();
                page("Aliases", all, input)
            }
            "CreateAlias" | "UpdateAlias" => {
                let name = need(input, "AliasName")?;
                if !name.starts_with("alias/") || name.len() < 7 || name.starts_with("alias/aws/") {
                    return Err(bad("Alias must start with the prefix \"alias/\" and must not start with \"alias/aws/\""));
                }
                let arn = Self::arn(scope, name);
                let target = self.find(need(input, "TargetKeyId")?, scope)?;
                match (op, self.kv.get(ALIAS, &arn)?) {
                    ("CreateAlias", Some(_)) => return Err(error("AlreadyExistsException", format!("An alias with the name {arn} already exists"))),
                    ("UpdateAlias", None) => return Err(error("NotFoundException", format!("Alias {arn} is not found."))),
                    _ => {}
                }
                self.kv.put(ALIAS, &arn, &json!({"AliasName": name, "AliasArn": arn, "TargetKeyId": target["id"], "at": now_ms()}))?;
                Ok(json!({}))
            }
            "DeleteAlias" => {
                let arn = Self::arn(scope, need(input, "AliasName")?);
                self.kv.get(ALIAS, &arn)?.ok_or_else(|| error("NotFoundException", format!("Alias {arn} is not found.")))?;
                self.kv.delete(ALIAS, &arn)?;
                Ok(json!({}))
            }
            "Encrypt" => {
                let plain = bytes(input, "Plaintext")?;
                if plain.len() > 4096 {
                    return Err(bad("1 validation error detected: Value at 'plaintext' failed to satisfy constraint: Member must have length less than or equal to 4096"));
                }
                let k = self.usable(need(input, "KeyId")?, "ENCRYPT_DECRYPT", scope)?;
                let a = input["EncryptionAlgorithm"].as_str().unwrap_or("SYMMETRIC_DEFAULT");
                Ok(json!({"CiphertextBlob": B64.encode(self.encrypt(&k, a, &plain, &context(&input["EncryptionContext"]))?), "KeyId": k["arn"], "EncryptionAlgorithm": a}))
            }
            "Decrypt" => {
                let a = input["EncryptionAlgorithm"].as_str().unwrap_or("SYMMETRIC_DEFAULT");
                let (k, plain) = self.decrypt(&bytes(input, "CiphertextBlob")?, &input["KeyId"], a, &context(&input["EncryptionContext"]), scope)?;
                Ok(json!({"KeyId": k["arn"], "Plaintext": B64.encode(plain), "EncryptionAlgorithm": a}))
            }
            "ReEncrypt" => {
                let from = input["SourceEncryptionAlgorithm"].as_str().unwrap_or("SYMMETRIC_DEFAULT");
                let to = input["DestinationEncryptionAlgorithm"].as_str().unwrap_or("SYMMETRIC_DEFAULT");
                let (source, plain) = self.decrypt(&bytes(input, "CiphertextBlob")?, &input["SourceKeyId"], from, &context(&input["SourceEncryptionContext"]), scope)?;
                let k = self.usable(need(input, "DestinationKeyId")?, "ENCRYPT_DECRYPT", scope)?;
                let data = self.encrypt(&k, to, &plain, &context(&input["DestinationEncryptionContext"]))?;
                Ok(json!({"CiphertextBlob": B64.encode(data), "SourceKeyId": source["arn"], "KeyId": k["arn"], "SourceEncryptionAlgorithm": from, "DestinationEncryptionAlgorithm": to}))
            }
            "GenerateDataKey" | "GenerateDataKeyWithoutPlaintext" => {
                let k = self.usable(need(input, "KeyId")?, "ENCRYPT_DECRYPT", scope)?;
                allowed(&k, "SYMMETRIC_DEFAULT")?;
                let n = match (input["KeySpec"].as_str(), input["NumberOfBytes"].as_u64()) {
                    (Some("AES_256"), None) => 32,
                    (Some("AES_128"), None) => 16,
                    (None, Some(n)) if (1..=1024).contains(&n) => n as usize,
                    _ => return Err(bad("Please specify either number of bytes or key spec.")),
                };
                let plain = random(n)?;
                let mut out = json!({"CiphertextBlob": B64.encode(seal(&k, &plain, &context(&input["EncryptionContext"]))?), "KeyId": k["arn"]});
                if op == "GenerateDataKey" {
                    out["Plaintext"] = json!(B64.encode(plain));
                }
                Ok(out)
            }
            "GenerateRandom" => {
                let n = input["NumberOfBytes"].as_u64().filter(|n| (1..=1024).contains(n)).ok_or_else(|| bad("NumberOfBytes must be between 1 and 1024"))?;
                Ok(json!({"Plaintext": B64.encode(random(n as usize)?)}))
            }
            "Sign" | "Verify" => {
                let k = self.usable(need(input, "KeyId")?, "SIGN_VERIFY", scope)?;
                let a = need(input, "SigningAlgorithm")?;
                allowed(&k, a)?;
                let d = message_digest(input, a)?;
                if op == "Sign" {
                    return Ok(json!({"KeyId": k["arn"], "Signature": B64.encode(sign(&k, a, &d)?), "SigningAlgorithm": a}));
                }
                if !verify(&k, a, &d, &bytes(input, "Signature")?)? {
                    return Err(error("KMSInvalidSignatureException", ""));
                }
                Ok(json!({"KeyId": k["arn"], "SignatureValid": true, "SigningAlgorithm": a}))
            }
            "GetPublicKey" => {
                let k = key()?;
                if k["spec"] == "SYMMETRIC_DEFAULT" || k["usage"] == "GENERATE_VERIFY_MAC" {
                    return Err(error("UnsupportedOperationException", "This key has no public key"));
                }
                let (kind, list) = algorithms(&k);
                let mut out = json!({"KeyId": k["arn"], "PublicKey": B64.encode(public_der(&k)?), "KeySpec": k["spec"], "CustomerMasterKeySpec": k["spec"], "KeyUsage": k["usage"]});
                out[kind] = json!(list);
                Ok(out)
            }
            "GenerateMac" | "VerifyMac" => {
                let k = self.usable(need(input, "KeyId")?, "GENERATE_VERIFY_MAC", scope)?;
                let a = need(input, "MacAlgorithm")?;
                allowed(&k, a)?;
                let m = bytes(input, "Message")?;
                if op == "GenerateMac" {
                    return Ok(json!({"KeyId": k["arn"], "Mac": B64.encode(hmac::sign(&hmac_key(&k)?, &m)), "MacAlgorithm": a}));
                }
                hmac::verify(&hmac_key(&k)?, &m, &bytes(input, "Mac")?).map_err(|_| error("KMSInvalidMacException", ""))?;
                Ok(json!({"KeyId": k["arn"], "MacValid": true, "MacAlgorithm": a}))
            }
            "EnableKey" | "DisableKey" | "UpdateKeyDescription" | "PutKeyPolicy" | "TagResource" | "UntagResource" | "EnableKeyRotation" | "DisableKeyRotation" | "RotateKeyOnDemand" => {
                let mut k = own()?;
                if !k["deletion"].is_null() {
                    return Err(error("KMSInvalidStateException", format!("{} is pending deletion.", k["arn"].as_str().unwrap_or(""))));
                }
                if op.contains("Rot") && k["spec"] != "SYMMETRIC_DEFAULT" {
                    return Err(error("UnsupportedOperationException", "Only symmetric encryption keys can be rotated"));
                }
                match op {
                    "EnableKey" => k["enabled"] = json!(true),
                    "DisableKey" => k["enabled"] = json!(false),
                    "UpdateKeyDescription" => k["description"] = input["Description"].clone(),
                    "PutKeyPolicy" => {
                        let p = need(input, "Policy")?;
                        serde_json::from_str::<Value>(p).map_err(|_| error("MalformedPolicyDocumentException", "The policy is not valid JSON"))?;
                        k["policy"] = json!(p);
                    }
                    "EnableKeyRotation" => k["rotation"] = json!({"days": input["RotationPeriodInDays"].as_i64().unwrap_or(365), "since": now_ms()}),
                    "DisableKeyRotation" => k["rotation"] = Value::Null,
                    "RotateKeyOnDemand" => k["material"].as_array_mut().unwrap().push(json!(B64.encode(generate("SYMMETRIC_DEFAULT")?))),
                    _ => {
                        let new = input["Tags"].as_array().cloned().unwrap_or_default();
                        let tags = k["tags"].as_array_mut().unwrap();
                        tags.retain(|t| !new.iter().any(|n| n["TagKey"] == t["TagKey"]) && !input["TagKeys"].as_array().is_some_and(|k| k.contains(&t["TagKey"])));
                        tags.extend(new);
                    }
                }
                self.save(&k)?;
                Ok(if op == "RotateKeyOnDemand" { json!({"KeyId": k["id"]}) } else { json!({}) })
            }
            "ScheduleKeyDeletion" => {
                let mut k = own()?;
                let days = input["PendingWindowInDays"].as_i64().unwrap_or(30);
                if !(7..=30).contains(&days) {
                    return Err(bad("PendingWindowInDays must be between 7 and 30"));
                }
                if !k["deletion"].is_null() {
                    return Err(error("KMSInvalidStateException", format!("{} is pending deletion.", k["arn"].as_str().unwrap_or(""))));
                }
                k["deletion"] = json!(now_ms() + days * DAY);
                self.save(&k)?;
                Ok(json!({"KeyId": k["arn"], "DeletionDate": k["deletion"].as_i64().unwrap() / 1000, "KeyState": "PendingDeletion", "PendingWindowInDays": days}))
            }
            "CancelKeyDeletion" => {
                let mut k = own()?;
                if k["deletion"].is_null() {
                    return Err(error("KMSInvalidStateException", format!("{} is not pending deletion.", k["arn"].as_str().unwrap_or(""))));
                }
                k["deletion"] = Value::Null;
                // As on AWS, the key comes back disabled.
                k["enabled"] = json!(false);
                self.save(&k)?;
                Ok(json!({"KeyId": k["arn"]}))
            }
            "GetKeyRotationStatus" => {
                let k = key()?;
                let r = &k["rotation"];
                let mut out = json!({"KeyId": k["arn"], "KeyRotationEnabled": !r.is_null()});
                if let (Some(days), Some(since)) = (r["days"].as_i64(), r["since"].as_i64()) {
                    out["RotationPeriodInDays"] = json!(days);
                    out["NextRotationDate"] = json!((since + days * DAY) / 1000);
                }
                Ok(out)
            }
            "GetKeyPolicy" => Ok(json!({"Policy": key()?["policy"], "PolicyName": "default"})),
            "ListKeyPolicies" => key().map(|_| json!({"PolicyNames": ["default"], "Truncated": false})),
            "ListResourceTags" => Ok(json!({"Tags": key()?["tags"], "Truncated": false})),
            _ => Err(AwsError::not_implemented(format!("kms:{op}"))),
        }
    }
}

fn allowed(k: &Value, algorithm: &str) -> Result<()> {
    if algorithms(k).1.contains(&algorithm) {
        return Ok(());
    }
    Err(error("InvalidKeyUsageException", format!("Algorithm {algorithm} is incompatible with key spec {}.", k["spec"].as_str().unwrap_or(""))))
}

fn page(name: &str, all: Vec<Value>, input: &Value) -> Result<Value> {
    let from = input["Marker"].as_str().map_or(Ok(0), |m| m.parse::<usize>().map_err(|_| error("InvalidMarkerException", "The marker is not valid")))?;
    let limit = input["Limit"].as_u64().unwrap_or(100).clamp(1, 1000) as usize;
    let more = all.len() > from + limit;
    let mut out = json!({"Truncated": more});
    out[name] = all.into_iter().skip(from).take(limit).collect();
    if more {
        out["NextMarker"] = json!((from + limit).to_string());
    }
    Ok(out)
}
