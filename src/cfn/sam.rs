//! Turns the short resource types of the Serverless Application Model into ordinary ones.
//! Written from the SAM documentation, which also says how the new resources are named.
use super::template::text;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, String>;

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn pairs(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}
fn hash(v: &Value) -> String {
    hex::encode(Sha256::digest(v.to_string()))[..10].to_string()
}
fn att(name: &str, a: &str) -> Value {
    json!({"Fn::GetAtt": [name, a]})
}
/// Only letters and digits, as names in a template must be.
fn plain(s: &str) -> String {
    s.split(|c: char| !c.is_ascii_alphanumeric()).map(|p| { let mut c = p.chars(); c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + c.as_str()) }).collect()
}
fn tags(v: &Value) -> Value {
    pairs(v).map(|(k, v)| json!({"Key": k, "Value": v})).collect()
}
/// Copies the named properties. `New=Old` gives one another name.
fn take(p: &Value, names: &str) -> Value {
    names.split(' ').map(|n| n.split_once('=').unwrap_or((n, n))).filter(|(_, o)| !p[*o].is_null()).map(|(n, o)| (n.to_string(), p[o].clone())).collect::<Map<_, _>>().into()
}
/// Refuses what would otherwise be lost without a word.
fn only(p: &Value, what: &str, known: &str) -> Result<()> {
    match pairs(p).find(|(k, _)| !known.split(' ').any(|n| n == k.as_str())) {
        Some((k, _)) => Err(format!("{what}: the property {k} is not implemented by this emulator yet")),
        None => Ok(()),
    }
}
/// A resource's own values win over the global ones; lists are joined.
fn merge(global: &Value, own: &Value) -> Value {
    match (global, own) {
        (Value::Object(g), Value::Object(o)) if super::function(own).is_none() && super::function(global).is_none() => {
            let mut out = g.clone();
            for (k, v) in o { out.insert(k.clone(), g.get(k).map_or(v.clone(), |g| merge(g, v))); }
            Value::Object(out)
        }
        (Value::Array(g), Value::Array(o)) => g.iter().chain(o).cloned().collect(),
        (g, Value::Null) => g.clone(),
        (_, o) => o.clone(),
    }
}
/// `s3://bucket/key`, or the same as an object.
fn place(v: &Value, what: &str, names: [&str; 3]) -> Result<Value> {
    if let Some((b, k)) = v.as_str().and_then(|u| u.strip_prefix("s3://")).and_then(|u| u.split_once('/')) { return Ok(json!({names[0]: b, names[1]: k})) }
    if v["Bucket"].is_null() { return Err(format!("{what} must be a place in S3. Run `sam build` and `sam package`, or `sam deploy`, which upload the files")) }
    let mut out = json!({names[0]: v["Bucket"], names[1]: v["Key"]});
    if !v["Version"].is_null() { out[names[2]] = v["Version"].clone(); }
    Ok(out)
}

struct Sam<'a> {
    region: &'a str,
    out: Map<String, Value>,
    /// `Function.Version` and the like stand for a resource that was made here.
    names: BTreeMap<String, String>,
    /// REST and HTTP APIs, with the routes found so far.
    apis: BTreeMap<String, Api>,
    globals: Value,
}
#[derive(Default)]
struct Api {
    http: bool,
    p: Value,
    base: Value,
    routes: Vec<(String, String, Value, String)>,
}

pub fn expand(mut t: Value, region: &str) -> Result<Value> {
    let globals = t.as_object_mut().unwrap().shift_remove("Globals").unwrap_or_default();
    only(&globals, "Globals", "Function Api HttpApi SimpleTable StateMachine LayerVersion")?;
    let mut s = Sam { region, out: Map::new(), names: BTreeMap::new(), apis: BTreeMap::new(), globals };
    let all = t["Resources"].as_object().cloned().unwrap_or_default();
    for (n, r) in &all {
        if !r["Type"].as_str().is_some_and(|k| k.starts_with("AWS::Serverless::")) { s.out.insert(n.clone(), r.clone()); }
    }
    // APIs first, so that functions can add routes to them.
    for (n, r) in &all {
        let http = r["Type"] == "AWS::Serverless::HttpApi";
        if !http && r["Type"] != "AWS::Serverless::Api" { continue }
        let p = merge(&s.globals[if http { "HttpApi" } else { "Api" }], &r["Properties"]);
        s.apis.insert(n.clone(), Api { http, p, base: s.base(r), routes: vec![] });
    }
    for (n, r) in &all {
        let k = r["Type"].as_str().unwrap_or("");
        let Some(k) = k.strip_prefix("AWS::Serverless::") else { continue };
        let p = merge(&s.globals[k], &r["Properties"]);
        let base = s.base(r);
        match k {
            "Function" => s.function(n, &p, base)?,
            "SimpleTable" => {
                only(&p, n, "PrimaryKey ProvisionedThroughput TableName SSESpecification Tags PointInTimeRecoverySpecification")?;
                let key = p["PrimaryKey"]["Name"].as_str().unwrap_or("id");
                let kind = match p["PrimaryKey"]["Type"].as_str() { Some("Number") => "N", Some("Binary") => "B", _ => "S" };
                let mut d = take(&p, "TableName SSESpecification ProvisionedThroughput PointInTimeRecoverySpecification");
                (d["AttributeDefinitions"], d["KeySchema"], d["Tags"]) = (json!([{"AttributeName": key, "AttributeType": kind}]), json!([{"AttributeName": key, "KeyType": "HASH"}]), tags(&p["Tags"]));
                if p["ProvisionedThroughput"].is_null() { d["BillingMode"] = json!("PAY_PER_REQUEST"); }
                s.add(n, "AWS::DynamoDB::Table", d, &base);
            }
            "LayerVersion" => {
                only(&p, n, "LayerName Description ContentUri CompatibleRuntimes CompatibleArchitectures LicenseInfo RetentionPolicy")?;
                let mut d = take(&p, "Description CompatibleRuntimes CompatibleArchitectures LicenseInfo");
                (d["LayerName"], d["Content"]) = (if p["LayerName"].is_null() { json!(n) } else { p["LayerName"].clone() }, place(&p["ContentUri"], &format!("{n}: ContentUri"), ["S3Bucket", "S3Key", "S3ObjectVersion"])?);
                let id = format!("{n}{}", hash(&d));
                let mut base = base;
                base["DeletionPolicy"] = json!(if p["RetentionPolicy"] == "Delete" { "Delete" } else { "Retain" });
                s.names.insert(n.clone(), id.clone());
                s.add(&id, "AWS::Lambda::LayerVersion", d, &base);
            }
            "StateMachine" => s.machine(n, &p, base)?,
            "Api" | "HttpApi" => {}
            k => return Err(format!("{n}: the resource type AWS::Serverless::{k} is not implemented by this emulator yet")),
        }
    }
    for (n, a) in std::mem::take(&mut s.apis) { if a.http { s.http_api(&n, &a)? } else { s.rest_api(&n, &a)? } }
    t["Resources"] = s.out.into();
    rename(&mut t, &s.names);
    Ok(t)
}

/// Changes references to names that only exist in the short form.
fn rename(v: &mut Value, names: &BTreeMap<String, String>) {
    if let Value::Object(o) = v {
        if let Some(Value::String(r)) = o.get_mut("Ref") && let Some(n) = names.get(r) { *r = n.clone(); }
        if let Some(Value::Array(a)) = o.get_mut("Fn::GetAtt") && let Some(n) = a.first().and_then(Value::as_str).and_then(|r| names.get(r)) { a[0] = json!(n); }
        if let Some(sub) = o.get_mut("Fn::Sub") {
            let t = if sub.is_array() { &mut sub[0] } else { sub };
            if let Value::String(t) = t { for (from, to) in names { *t = t.replace(&format!("${{{from}}}"), &format!("${{{to}}}")).replace(&format!("${{{from}.Arn}}"), &format!("${{{to}}}")); } }
        }
        if let Some(d) = o.get_mut("DependsOn") {
            for x in if let Value::Array(a) = d { a.iter_mut().collect::<Vec<_>>() } else { vec![d] } { if let Some(n) = x.as_str().and_then(|x| names.get(x)) { *x = json!(n); } }
        }
    }
    match v { Value::Object(o) => o.values_mut().for_each(|v| rename(v, names)), Value::Array(a) => a.iter_mut().for_each(|v| rename(v, names)), _ => {} }
}

impl Sam<'_> {
    fn base(&self, r: &Value) -> Value {
        take(r, "Condition DependsOn Metadata DeletionPolicy UpdateReplacePolicy")
    }
    fn add(&mut self, name: &str, kind: &str, props: Value, base: &Value) {
        let mut r = base.clone();
        (r["Type"], r["Properties"]) = (json!(kind), props);
        self.out.insert(name.into(), r);
    }

    /// A role that a service can take on, with the policies that were asked for.
    fn role(&mut self, name: &str, p: &Value, service: &str, managed: Vec<Value>, base: &Value) -> Result<Value> {
        let (mut arns, mut own) = (managed, vec![]);
        let given: Vec<Value> = match &p["Policies"] { Value::Array(a) => a.clone(), Value::Null => vec![], v => vec![v.clone()] };
        for (i, x) in given.iter().enumerate() {
            match x {
                Value::String(a) if a.starts_with("arn:") => arns.push(json!(a)),
                Value::String(a) => arns.push(json!({"Fn::Sub": format!("arn:${{AWS::Partition}}:iam::aws:policy/{a}")})),
                x if super::function(x).is_some() => arns.push(x.clone()),
                x => {
                    let d = if x["Statement"].is_null() { let (k, a) = pairs(x).next().ok_or("A policy is empty")?; ready_made(k, a)? } else { let mut d = x.clone(); if d["Version"].is_null() { d["Version"] = json!("2012-10-17"); } d };
                    own.push(json!({"PolicyName": format!("{name}Policy{i}"), "PolicyDocument": d}));
                }
            }
        }
        let id = format!("{name}Role");
        let mut r = json!({"AssumeRolePolicyDocument": p["AssumeRolePolicyDocument"], "ManagedPolicyArns": arns, "Policies": own, "Tags": tags(&p["Tags"])});
        if r["AssumeRolePolicyDocument"].is_null() { r["AssumeRolePolicyDocument"] = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": ["sts:AssumeRole"], "Principal": {"Service": [service]}}]}); }
        if !p["PermissionsBoundary"].is_null() { r["PermissionsBoundary"] = p["PermissionsBoundary"].clone(); }
        if !p["RolePath"].is_null() { r["Path"] = p["RolePath"].clone(); }
        self.add(&id, "AWS::IAM::Role", r, &take(base, "Condition"));
        Ok(att(&id, "Arn"))
    }

    fn function(&mut self, n: &str, p: &Value, base: Value) -> Result<()> {
        only(p, n, "FunctionName Description CodeUri InlineCode ImageUri ImageConfig PackageType Handler Runtime MemorySize Timeout Role Policies AssumeRolePolicyDocument PermissionsBoundary RolePath Environment Events Layers Tracing Tags VpcConfig KmsKeyArn DeadLetterQueue ReservedConcurrentExecutions EphemeralStorage Architectures LoggingConfig SnapStart AutoPublishAlias AutoPublishCodeSha256 AutoPublishAliasAllProperties VersionDescription FunctionUrlConfig EventInvokeConfig RuntimeManagementConfig RecursiveLoop PropagateTags")?;
        let when = take(&base, "Condition");
        let mut f = take(p, "FunctionName Description Handler Runtime MemorySize Timeout Environment Layers VpcConfig KmsKeyArn ReservedConcurrentExecutions EphemeralStorage Architectures LoggingConfig SnapStart PackageType ImageConfig RuntimeManagementConfig RecursiveLoop");
        f["Code"] = if !p["InlineCode"].is_null() { json!({"ZipFile": p["InlineCode"]}) } else if !p["ImageUri"].is_null() { json!({"ImageUri": p["ImageUri"]}) } else { place(&p["CodeUri"], &format!("{n}: CodeUri"), ["S3Bucket", "S3Key", "S3ObjectVersion"])? };
        f["Tags"] = tags(&p["Tags"]);
        let mut managed = vec![json!({"Fn::Sub": "arn:${AWS::Partition}:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole"})];
        if !p["Tracing"].is_null() {
            f["TracingConfig"] = json!({"Mode": p["Tracing"]});
            managed.push(json!({"Fn::Sub": "arn:${AWS::Partition}:iam::aws:policy/AWSXRayDaemonWriteAccess"}));
        }
        if !p["VpcConfig"].is_null() { managed.push(json!({"Fn::Sub": "arn:${AWS::Partition}:iam::aws:policy/service-role/AWSLambdaVPCAccessExecutionRole"})); }
        if !p["DeadLetterQueue"].is_null() { f["DeadLetterConfig"] = json!({"TargetArn": p["DeadLetterQueue"]["TargetArn"]}); }
        f["Role"] = if p["Role"].is_null() { self.role(n, p, "lambda.amazonaws.com", managed, &base)? } else { p["Role"].clone() };
        self.add(n, "AWS::Lambda::Function", f.clone(), &base);

        // With an alias, everything that calls the function goes through it.
        let (mut target, mut qualifier) = (json!({"Ref": n}), Value::Null);
        let mut arn = att(n, "Arn");
        if let Some(alias) = text(&p["AutoPublishAlias"]) {
            let of = if !p["AutoPublishCodeSha256"].is_null() { p["AutoPublishCodeSha256"].clone() } else if p["AutoPublishAliasAllProperties"] == true { f.clone() } else { f["Code"].clone() };
            let (v, a) = (format!("{n}Version{}", hash(&of)), format!("{n}Alias{}", alias.chars().filter(char::is_ascii_alphanumeric).collect::<String>()));
            let mut d = json!({"FunctionName": {"Ref": n}});
            if !p["VersionDescription"].is_null() { d["Description"] = p["VersionDescription"].clone(); }
            let mut keep = when.clone();
            keep["DeletionPolicy"] = json!("Retain");
            self.add(&v, "AWS::Lambda::Version", d, &keep);
            self.add(&a, "AWS::Lambda::Alias", json!({"Name": alias, "FunctionName": {"Ref": n}, "FunctionVersion": att(&v, "Version")}), &when);
            self.names.insert(format!("{n}.Version"), v);
            self.names.insert(format!("{n}.Alias"), a.clone());
            (target, arn, qualifier) = (json!({"Ref": a}), json!({"Ref": a}), json!(alias));
        }
        let c = &p["EventInvokeConfig"];
        if !c.is_null() {
            only(c, n, "MaximumEventAgeInSeconds MaximumRetryAttempts DestinationConfig")?;
            let mut d = take(c, "MaximumEventAgeInSeconds MaximumRetryAttempts");
            for (k, x) in pairs(&c["DestinationConfig"]) {
                if x["Destination"].is_null() { return Err(format!("{n}: {k} needs a Destination. Making one by itself is not implemented by this emulator yet")) }
                d["DestinationConfig"][k] = json!({"Destination": x["Destination"]});
            }
            (d["FunctionName"], d["Qualifier"]) = (json!({"Ref": n}), if qualifier.is_null() { json!("$LATEST") } else { qualifier.clone() });
            self.add(&format!("{n}EventInvokeConfig"), "AWS::Lambda::EventInvokeConfig", d, &when);
        }
        let u = &p["FunctionUrlConfig"];
        if !u.is_null() {
            only(u, n, "AuthType Cors InvokeMode")?;
            let mut d = take(u, "AuthType Cors InvokeMode");
            d["TargetFunctionArn"] = json!({"Ref": n});
            if !qualifier.is_null() { d["Qualifier"] = qualifier.clone(); }
            self.add(&format!("{n}Url"), "AWS::Lambda::Url", d, &when);
            if u["AuthType"] == "NONE" { self.add(&format!("{n}UrlPublicPermissions"), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunctionUrl", "FunctionName": target, "Principal": "*", "FunctionUrlAuthType": "NONE"}), &when); }
        }
        for (e, about) in pairs(&p["Events"]) { self.trigger(n, e, about, &target, &arn, &when)?; }
        Ok(())
    }

    fn trigger(&mut self, n: &str, e: &str, about: &Value, target: &Value, arn: &Value, when: &Value) -> Result<()> {
        let (id, p, kind) = (format!("{n}{e}"), &about["Properties"], about["Type"].as_str().unwrap_or(""));
        let who = format!("{n}: the event {e}");
        let allow = |s: &mut Self, service: &str, from: Value| s.add(&format!("{id}Permission"), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunction", "FunctionName": target, "Principal": service, "SourceArn": from}), when);
        match kind {
            "Api" | "HttpApi" => {
                let http = kind == "HttpApi";
                only(p, &who, if http { "Path Method ApiId PayloadFormatVersion TimeoutInMillis Auth" } else { "Path Method RestApiId Auth RequestParameters RequestModel" })?;
                if !p["RequestParameters"].is_null() || !p["RequestModel"].is_null() { return Err(format!("{who}: RequestParameters and RequestModel are not implemented by this emulator yet")) }
                let given = &p[if http { "ApiId" } else { "RestApiId" }];
                let api = given["Ref"].as_str().or(given.as_str()).map(String::from).unwrap_or_else(|| if http { "ServerlessHttpApi" } else { "ServerlessRestApi" }.into());
                if !self.apis.contains_key(&api) {
                    if !given.is_null() { return Err(format!("{who}: {} must refer to an API in this template", if http { "ApiId" } else { "RestApiId" })) }
                    let mut own = self.globals[kind].clone();
                    if !own.is_object() { own = json!({}); }
                    if !http { own["StageName"] = json!("Prod"); }
                    self.apis.insert(api.clone(), Api { http, p: own, base: json!({}), routes: vec![] });
                }
                let (path, method) = (p["Path"].as_str().unwrap_or("/$default").to_string(), p["Method"].as_str().unwrap_or("any").to_uppercase());
                let method = if method == "X-AMAZON-APIGATEWAY-ANY-METHOD" { "ANY".into() } else { method };
                let mut x = json!({"arn": arn, "function": target, "auth": p["Auth"], "when": when, "event": id});
                for k in ["PayloadFormatVersion", "TimeoutInMillis"] { if !p[k].is_null() { x[k] = p[k].clone(); } }
                self.apis.get_mut(&api).unwrap().routes.push((path, method, x, id));
            }
            "SQS" | "DynamoDB" => {
                only(p, &who, "Queue Stream BatchSize Enabled MaximumBatchingWindowInSeconds StartingPosition FunctionResponseTypes FilterCriteria MaximumRetryAttempts MaximumRecordAgeInSeconds ParallelizationFactor BisectBatchOnFunctionError DestinationConfig ScalingConfig TumblingWindowInSeconds KmsKeyArn")?;
                let mut d = take(p, "BatchSize Enabled MaximumBatchingWindowInSeconds StartingPosition FunctionResponseTypes FilterCriteria MaximumRetryAttempts MaximumRecordAgeInSeconds ParallelizationFactor BisectBatchOnFunctionError DestinationConfig ScalingConfig TumblingWindowInSeconds KmsKeyArn EventSourceArn=Queue");
                if kind == "DynamoDB" { d["EventSourceArn"] = p["Stream"].clone(); }
                d["FunctionName"] = target.clone();
                self.add(&id, "AWS::Lambda::EventSourceMapping", d, when);
                // The role that was made for the function may read it.
                let policy = if kind == "SQS" { "service-role/AWSLambdaSQSQueueExecutionRole" } else { "service-role/AWSLambdaDynamoDBExecutionRole" };
                if let Some(a) = self.out.get_mut(&format!("{n}Role")).and_then(|r| r["Properties"]["ManagedPolicyArns"].as_array_mut()) {
                    let x = json!({"Fn::Sub": format!("arn:${{AWS::Partition}}:iam::aws:policy/{policy}")});
                    if !a.contains(&x) { a.push(x); }
                }
            }
            "SNS" => {
                only(p, &who, "Topic FilterPolicy FilterPolicyScope RedrivePolicy")?;
                let mut d = take(p, "FilterPolicy FilterPolicyScope RedrivePolicy TopicArn=Topic");
                (d["Protocol"], d["Endpoint"]) = (json!("lambda"), arn.clone());
                self.add(&id, "AWS::SNS::Subscription", d, when);
                allow(self, "sns.amazonaws.com", p["Topic"].clone());
            }
            "S3" => {
                only(p, &who, "Bucket Events Filter")?;
                let bucket = p["Bucket"]["Ref"].as_str().ok_or_else(|| format!("{who}: Bucket must refer to a bucket in this template"))?.to_string();
                // The bucket needs the permission before it exists itself, so its ARN is not used here.
                self.add(&format!("{id}Permission"), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunction", "FunctionName": target, "Principal": "s3.amazonaws.com", "SourceAccount": {"Ref": "AWS::AccountId"}}), when);
                let b = self.out.get_mut(&bucket).filter(|b| b["Type"] == "AWS::S3::Bucket").ok_or_else(|| format!("{who}: Bucket must refer to a bucket in this template"))?;
                let events: Vec<Value> = if p["Events"].is_array() { list(&p["Events"]).cloned().collect() } else { vec![p["Events"].clone()] };
                if !b["Properties"].is_object() { b["Properties"] = json!({}); }
                let c = &mut b["Properties"]["NotificationConfiguration"]["LambdaConfigurations"];
                if !c.is_array() { *c = json!([]); }
                for x in events { let mut l = json!({"Event": x, "Function": arn}); if !p["Filter"].is_null() { l["Filter"] = p["Filter"].clone(); } c.as_array_mut().unwrap().push(l); }
                let mut d: Vec<Value> = match &b["DependsOn"] { Value::Array(a) => a.clone(), Value::Null => vec![], v => vec![v.clone()] };
                d.push(json!(format!("{id}Permission")));
                b["DependsOn"] = json!(d);
            }
            "Schedule" | "EventBridgeRule" | "CloudWatchEvent" => {
                self.rule(&id, &who, p, json!({"Arn": arn, "Id": format!("{id}LambdaTarget")}), when)?;
                allow(self, "events.amazonaws.com", att(&id, "Arn"));
            }
            k => return Err(format!("{who}: the type {k} is not implemented by this emulator yet")),
        }
        Ok(())
    }

    fn rule(&mut self, id: &str, who: &str, p: &Value, mut target: Value, when: &Value) -> Result<()> {
        only(p, who, "Schedule Name Description Enabled State Input InputPath InputTransformer Pattern EventBusName RetryPolicy DeadLetterConfig RuleName Target")?;
        for k in ["Input", "InputPath", "InputTransformer", "RetryPolicy"] { if !p[k].is_null() { target[k] = p[k].clone(); } }
        if !p["DeadLetterConfig"].is_null() { target["DeadLetterConfig"] = json!({"Arn": p["DeadLetterConfig"]["Arn"]}); }
        if !p["Target"]["Id"].is_null() { target["Id"] = p["Target"]["Id"].clone(); }
        let mut d = take(p, "Description State EventBusName Name Name=RuleName ScheduleExpression=Schedule EventPattern=Pattern");
        if !p["Enabled"].is_null() { d["State"] = json!(if p["Enabled"] == false { "DISABLED" } else { "ENABLED" }); }
        d["Targets"] = json!([target]);
        self.add(id, "AWS::Events::Rule", d, when);
        Ok(())
    }

    fn machine(&mut self, n: &str, p: &Value, base: Value) -> Result<()> {
        only(p, n, "Definition DefinitionUri DefinitionSubstitutions Name Type Role Policies PermissionsBoundary RolePath Logging Tracing Tags Events")?;
        let mut d = take(p, "DefinitionSubstitutions StateMachineName=Name StateMachineType=Type LoggingConfiguration=Logging TracingConfiguration=Tracing");
        if p["Definition"].is_null() { d["DefinitionS3Location"] = place(&p["DefinitionUri"], &format!("{n}: DefinitionUri"), ["Bucket", "Key", "Version"])?; } else { d["Definition"] = p["Definition"].clone(); }
        d["Tags"] = tags(&p["Tags"]);
        d["RoleArn"] = if p["Role"].is_null() { self.role(n, p, "states.amazonaws.com", vec![], &base)? } else { p["Role"].clone() };
        self.add(n, "AWS::StepFunctions::StateMachine", d, &base);
        let when = take(&base, "Condition");
        for (e, about) in pairs(&p["Events"]) {
            let (id, who) = (format!("{n}{e}"), format!("{n}: the event {e}"));
            if !["Schedule", "EventBridgeRule", "CloudWatchEvent"].contains(&about["Type"].as_str().unwrap_or("")) { return Err(format!("{who}: the type {} is not implemented by this emulator yet", about["Type"].as_str().unwrap_or(""))) }
            let role = self.role(&id, &json!({"Policies": [{"Statement": [{"Effect": "Allow", "Action": "states:StartExecution", "Resource": {"Ref": n}}]}]}), "events.amazonaws.com", vec![], &when)?;
            self.rule(&id, &who, &about["Properties"], json!({"Arn": {"Ref": n}, "Id": format!("{id}StepFunctionsTarget"), "RoleArn": role}), &when)?;
        }
        Ok(())
    }

    /// Who may call a route: its own setting, or else the API's.
    fn guard<'v>(api: &'v Value, route: &'v Value) -> Option<&'v str> {
        route["auth"]["Authorizer"].as_str().or(api["Auth"]["DefaultAuthorizer"].as_str()).filter(|a| *a != "NONE")
    }

    fn rest_api(&mut self, n: &str, a: &Api) -> Result<()> {
        let p = &a.p;
        only(p, n, "Name Description StageName Cors Auth BinaryMediaTypes EndpointConfiguration MinimumCompressionSize Variables TracingEnabled MethodSettings AccessLogSetting Tags DisableExecuteApiEndpoint ApiKeySourceType OpenApiVersion AlwaysDeploy PropagateTags")?;
        only(&p["Auth"], &format!("{n}: Auth"), "DefaultAuthorizer Authorizers ApiKeyRequired AddDefaultAuthorizerToCorsPreflight AddApiKeyRequiredToCorsPreflight")?;
        let when = take(&a.base, "Condition");
        let mut d = take(p, "Name Description BinaryMediaTypes MinimumCompressionSize DisableExecuteApiEndpoint ApiKeySourceType");
        if d["Name"].is_null() { d["Name"] = json!({"Ref": "AWS::StackName"}); }
        if let Some(v) = d["BinaryMediaTypes"].as_array_mut() { for t in v { if let Some(x) = t.as_str() { *t = json!(x.replace("~1", "/")); } } }
        d["Tags"] = tags(&p["Tags"]);
        if !p["EndpointConfiguration"].is_null() { d["EndpointConfiguration"] = if p["EndpointConfiguration"].is_string() { json!({"Types": [p["EndpointConfiguration"]]}) } else { json!({"Types": [p["EndpointConfiguration"]["Type"]]}) }; }
        self.add(n, "AWS::ApiGateway::RestApi", d, &a.base);
        for (k, x) in pairs(&p["Auth"]["Authorizers"]) {
            only(x, &format!("{n}: the authorizer {k}"), "FunctionArn FunctionPayloadType Identity")?;
            let request = x["FunctionPayloadType"] == "REQUEST";
            let i = &x["Identity"];
            let mut d = json!({"RestApiId": {"Ref": n}, "Name": k, "Type": if request { "REQUEST" } else { "TOKEN" }, "AuthorizerUri": self.uri(&x["FunctionArn"])});
            let sources: Vec<String> = [("Headers", "header"), ("QueryStrings", "querystring"), ("StageVariables", "stageVariables"), ("Context", "context")].iter().flat_map(|(k, t)| list(&i[*k]).filter_map(|v| Some(format!("{}.{}", if t.len() > 11 || *t == "context" { t.to_string() } else { format!("method.request.{t}") }, v.as_str()?))).collect::<Vec<_>>()).collect();
            if request { if !sources.is_empty() { d["IdentitySource"] = json!(sources.join(", ")); } } else { d["IdentitySource"] = json!(format!("method.request.header.{}", i["Header"].as_str().unwrap_or("Authorization"))); }
            if !i["ValidationExpression"].is_null() { d["IdentityValidationExpression"] = i["ValidationExpression"].clone(); }
            if !i["ReauthorizeEvery"].is_null() { d["AuthorizerResultTtlInSeconds"] = i["ReauthorizeEvery"].clone(); }
            self.add(&format!("{n}{}Authorizer", plain(k)), "AWS::ApiGateway::Authorizer", d, &when);
            self.add(&format!("{n}{}AuthorizerPermission", plain(k)), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunction", "FunctionName": x["FunctionArn"], "Principal": "apigateway.amazonaws.com", "SourceArn": {"Fn::Sub": format!("arn:${{AWS::Partition}}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:${{{n}}}/authorizers/*")}}), &when);
        }

        let mut methods = vec![];
        let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, method, x, event) in &a.routes {
            let at = self.folder(n, path, &when);
            let mut m = json!({"RestApiId": {"Ref": n}, "ResourceId": at, "HttpMethod": method, "AuthorizationType": "NONE", "Integration": {"Type": "AWS_PROXY", "IntegrationHttpMethod": "POST", "Uri": self.uri(&x["arn"])}});
            only(&x["auth"], &format!("{event}: Auth"), "Authorizer ApiKeyRequired AuthorizationScopes")?;
            if (x["auth"]["ApiKeyRequired"].is_null() && p["Auth"]["ApiKeyRequired"] == true) || x["auth"]["ApiKeyRequired"] == true { m["ApiKeyRequired"] = json!(true); }
            match Self::guard(p, x) {
                Some("AWS_IAM") => m["AuthorizationType"] = json!("AWS_IAM"),
                Some(g) => { if p["Auth"]["Authorizers"][g].is_null() { return Err(format!("{event}: the authorizer {g} is not defined in {n}")) } (m["AuthorizationType"], m["AuthorizerId"]) = (json!("CUSTOM"), json!({"Ref": format!("{n}{}Authorizer", plain(g))})); }
                None => {}
            }
            let id = format!("{n}Method{}{}", plain(method), plain(path));
            self.add(&id, "AWS::ApiGateway::Method", m, &x["when"]);
            methods.push(id);
            paths.entry(path.clone()).or_default().push(method.clone());
            let any = path.split('/').map(|p| if p.starts_with('{') { "*" } else { p }).collect::<Vec<_>>().join("/");
            self.add(&format!("{event}Permission{}", if n == "ServerlessRestApi" { "Prod" } else { "" }), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunction", "FunctionName": x["function"], "Principal": "apigateway.amazonaws.com", "SourceArn": {"Fn::Sub": format!("arn:${{AWS::Partition}}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:${{{n}}}/*/{}{any}", if method == "ANY" { "*" } else { method })}}), &x["when"]);
        }
        if methods.is_empty() { return Err(format!("{n}: an API needs at least one function with an Api event. DefinitionBody and DefinitionUri are not implemented by this emulator yet")) }
        if !p["Cors"].is_null() {
            let c = if p["Cors"].is_object() && super::function(&p["Cors"]).is_none() { p["Cors"].clone() } else { json!({"AllowOrigin": p["Cors"]}) };
            for (path, have) in &paths {
                if have.iter().any(|m| m == "OPTIONS" || m == "ANY") { continue }
                let mut all: Vec<&str> = have.iter().map(String::as_str).chain(["OPTIONS"]).collect();
                all.sort_unstable();
                let mut h = json!({"method.response.header.Access-Control-Allow-Origin": c["AllowOrigin"], "method.response.header.Access-Control-Allow-Methods": if c["AllowMethods"].is_null() { json!(format!("'{}'", all.join(","))) } else { c["AllowMethods"].clone() }});
                for (k, to) in [("AllowHeaders", "Allow-Headers"), ("MaxAge", "Max-Age")] { if !c[k].is_null() { h[format!("method.response.header.Access-Control-{to}")] = c[k].clone(); } }
                if c["AllowCredentials"] == true { h["method.response.header.Access-Control-Allow-Credentials"] = json!("'true'"); }
                let shown: Map<String, Value> = pairs(&h).map(|(k, _)| (k.clone(), json!(false))).collect();
                let id = format!("{n}MethodOPTIONS{}", plain(path));
                let at = self.folder(n, path, &when);
                self.add(&id, "AWS::ApiGateway::Method", json!({"RestApiId": {"Ref": n}, "ResourceId": at, "HttpMethod": "OPTIONS", "AuthorizationType": "NONE", "MethodResponses": [{"StatusCode": "200", "ResponseParameters": shown}],
                    "Integration": {"Type": "MOCK", "RequestTemplates": {"application/json": "{\"statusCode\": 200}"}, "IntegrationResponses": [{"StatusCode": "200", "ResponseParameters": h, "ResponseTemplates": {"application/json": "{}\n"}}]}}), &when);
                methods.push(id);
            }
        }
        // A deployment is a picture of the API, so a changed API needs a new one.
        let seen: Vec<&Value> = methods.iter().map(|m| &self.out[m]).collect();
        let deployment = format!("{n}Deployment{}", hash(&json!([seen, p["Auth"], p["BinaryMediaTypes"]])));
        let mut d = when.clone();
        d["DependsOn"] = json!(methods);
        self.add(&deployment, "AWS::ApiGateway::Deployment", json!({"RestApiId": {"Ref": n}}), &d);
        let stage = p["StageName"].as_str().map_or("".into(), plain_stage);
        let id = format!("{n}{stage}Stage");
        let mut d = take(p, "Variables TracingEnabled MethodSettings AccessLogSetting StageName");
        (d["RestApiId"], d["DeploymentId"], d["Tags"]) = (json!({"Ref": n}), json!({"Ref": deployment}), tags(&p["Tags"]));
        self.add(&id, "AWS::ApiGateway::Stage", d, &when);
        self.names.insert(format!("{n}.Stage"), id);
        self.names.insert(format!("{n}.Deployment"), deployment);
        Ok(())
    }

    /// The address API Gateway uses for a function.
    fn uri(&self, arn: &Value) -> Value {
        json!({"Fn::Join": ["", [format!("arn:aws:apigateway:{}:lambda:path/2015-03-31/functions/", self.region), arn, "/invocations"]]})
    }

    /// Makes a resource for every part of a path, and returns a reference to the last one.
    fn folder(&mut self, n: &str, path: &str, when: &Value) -> Value {
        let (mut parent, mut id) = (att(n, "RootResourceId"), format!("{n}Resource"));
        for part in path.split('/').filter(|p| !p.is_empty()) {
            id = format!("{id}{}{}", if part.starts_with('{') { "Var" } else { "" }, if part.bytes().all(|b| b.is_ascii_alphanumeric()) || part.starts_with('{') { plain(part) } else { format!("{}{}", plain(part), &hash(&json!(part))[..4]) });
            if !self.out.contains_key(&id) { self.add(&id, "AWS::ApiGateway::Resource", json!({"RestApiId": {"Ref": n}, "ParentId": parent, "PathPart": part}), when); }
            parent = json!({"Ref": id});
        }
        parent
    }

    fn http_api(&mut self, n: &str, a: &Api) -> Result<()> {
        let p = &a.p;
        only(p, n, "Name Description StageName CorsConfiguration Auth StageVariables Tags DisableExecuteApiEndpoint DefaultRouteSettings RouteSettings AccessLogSettings PropagateTags FailOnWarnings")?;
        only(&p["Auth"], &format!("{n}: Auth"), "DefaultAuthorizer Authorizers EnableIamAuthorizer")?;
        let when = take(&a.base, "Condition");
        let mut d = take(p, "Name Description DisableExecuteApiEndpoint");
        (d["ProtocolType"], d["Tags"]) = (json!("HTTP"), p["Tags"].clone());
        if d["Name"].is_null() { d["Name"] = json!({"Ref": "AWS::StackName"}); }
        if d["Tags"].is_null() { d.as_object_mut().unwrap().shift_remove("Tags"); }
        match &p["CorsConfiguration"] { Value::Bool(true) => d["CorsConfiguration"] = json!({"AllowOrigins": ["*"], "AllowHeaders": ["*"], "AllowMethods": ["*"]}), Value::Null | Value::Bool(false) => {} v => d["CorsConfiguration"] = v.clone() }
        self.add(n, "AWS::ApiGatewayV2::Api", d, &a.base);
        for (k, x) in pairs(&p["Auth"]["Authorizers"]) {
            only(x, &format!("{n}: the authorizer {k}"), "JwtConfiguration IdentitySource AuthorizationScopes FunctionArn AuthorizerPayloadFormatVersion EnableSimpleResponses Identity EnableFunctionDefaultPermissions")?;
            let mut d = json!({"ApiId": {"Ref": n}, "Name": k});
            if x["FunctionArn"].is_null() {
                let j = &x["JwtConfiguration"];
                (d["AuthorizerType"], d["IdentitySource"], d["JwtConfiguration"]) = (json!("JWT"), json!([x["IdentitySource"].as_str().unwrap_or("$request.header.Authorization")]), json!({"Issuer": if j["issuer"].is_null() { &j["Issuer"] } else { &j["issuer"] }, "Audience": if j["audience"].is_null() { &j["Audience"] } else { &j["audience"] }}));
            } else {
                let i = &x["Identity"];
                let from: Vec<String> = [("Headers", "$request.header."), ("QueryStrings", "$request.querystring."), ("StageVariables", "$stageVariables."), ("Context", "$context.")].iter().flat_map(|(k, t)| list(&i[*k]).filter_map(|v| Some(format!("{t}{}", v.as_str()?))).collect::<Vec<_>>()).collect();
                (d["AuthorizerType"], d["AuthorizerUri"], d["AuthorizerPayloadFormatVersion"]) = (json!("REQUEST"), self.uri(&x["FunctionArn"]), json!(text(&x["AuthorizerPayloadFormatVersion"]).map_or("2.0".into(), |v| if v.contains('.') { v } else { format!("{v}.0") })));
                if !from.is_empty() { d["IdentitySource"] = json!(from); }
                if !x["EnableSimpleResponses"].is_null() { d["EnableSimpleResponses"] = x["EnableSimpleResponses"].clone(); }
                if !i["ReauthorizeEvery"].is_null() { d["AuthorizerResultTtlInSeconds"] = i["ReauthorizeEvery"].clone(); }
                self.add(&format!("{n}{}AuthorizerPermission", plain(k)), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunction", "FunctionName": x["FunctionArn"], "Principal": "apigateway.amazonaws.com", "SourceArn": {"Fn::Sub": format!("arn:${{AWS::Partition}}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:${{{n}}}/authorizers/*")}}), &when);
            }
            self.add(&format!("{n}{}Authorizer", plain(k)), "AWS::ApiGatewayV2::Authorizer", d, &when);
        }
        for (path, method, x, event) in &a.routes {
            only(&x["auth"], &format!("{event}: Auth"), "Authorizer AuthorizationScopes")?;
            let key = if path == "/$default" || path == "$default" { "$default".to_string() } else { format!("{method} {path}") };
            let mut i = json!({"ApiId": {"Ref": n}, "IntegrationType": "AWS_PROXY", "IntegrationUri": x["arn"], "IntegrationMethod": "POST", "PayloadFormatVersion": text(&x["PayloadFormatVersion"]).map_or("2.0".into(), |v| if v.contains('.') { v } else { format!("{v}.0") })});
            if !x["TimeoutInMillis"].is_null() { i["TimeoutInMillis"] = x["TimeoutInMillis"].clone(); }
            self.add(&format!("{event}Integration"), "AWS::ApiGatewayV2::Integration", i, &x["when"]);
            let mut r = json!({"ApiId": {"Ref": n}, "RouteKey": key, "Target": {"Fn::Join": ["/", ["integrations", {"Ref": format!("{event}Integration")}]]}});
            match Self::guard(p, x) {
                Some("AWS_IAM") => r["AuthorizationType"] = json!("AWS_IAM"),
                Some(g) => {
                    let who = &p["Auth"]["Authorizers"][g];
                    if who.is_null() { return Err(format!("{event}: the authorizer {g} is not defined in {n}")) }
                    (r["AuthorizationType"], r["AuthorizerId"]) = (json!(if who["FunctionArn"].is_null() { "JWT" } else { "CUSTOM" }), json!({"Ref": format!("{n}{}Authorizer", plain(g))}));
                    let scopes = if x["auth"]["AuthorizationScopes"].is_null() { &who["AuthorizationScopes"] } else { &x["auth"]["AuthorizationScopes"] };
                    if !scopes.is_null() { r["AuthorizationScopes"] = scopes.clone(); }
                }
                None => {}
            }
            self.add(&format!("{event}Route"), "AWS::ApiGatewayV2::Route", r, &x["when"]);
            self.add(&format!("{event}Permission"), "AWS::Lambda::Permission", json!({"Action": "lambda:InvokeFunction", "FunctionName": x["function"], "Principal": "apigateway.amazonaws.com", "SourceArn": {"Fn::Sub": format!("arn:${{AWS::Partition}}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:${{{n}}}/*")}}), &x["when"]);
        }
        let mut d = take(p, "StageVariables DefaultRouteSettings RouteSettings AccessLogSettings StageName Tags");
        (d["ApiId"], d["AutoDeploy"]) = (json!({"Ref": n}), json!(true));
        let id = match p["StageName"].as_str() { None if p["StageName"].is_null() => { d["StageName"] = json!("$default"); format!("{n}ApiGatewayDefaultStage") } name => format!("{n}{}Stage", name.map_or("".into(), plain_stage)) };
        self.add(&id, "AWS::ApiGatewayV2::Stage", d, &when);
        self.names.insert(format!("{n}.Stage"), id);
        Ok(())
    }
}

fn plain_stage(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).collect()
}

/// The policy templates that are used most: what they allow, and on what.
fn ready_made(name: &str, a: &Value) -> Result<Value> {
    let arn = |service: &str, rest: &str, k: &str| json!({"Fn::Sub": [format!("arn:${{AWS::Partition}}:{service}:${{AWS::Region}}:${{AWS::AccountId}}:{rest}${{name}}"), {"name": a[k]}]});
    let table = || json!([arn("dynamodb", "table/", "TableName"), {"Fn::Sub": ["arn:${AWS::Partition}:dynamodb:${AWS::Region}:${AWS::AccountId}:table/${name}/index/*", {"name": a["TableName"]}]}]);
    let bucket = || json!([{"Fn::Sub": ["arn:${AWS::Partition}:s3:::${name}", {"name": a["BucketName"]}]}, {"Fn::Sub": ["arn:${AWS::Partition}:s3:::${name}/*", {"name": a["BucketName"]}]}]);
    const READ: &[&str] = &["dynamodb:GetItem", "dynamodb:Scan", "dynamodb:Query", "dynamodb:BatchGetItem", "dynamodb:DescribeTable"];
    const WRITE: &[&str] = &["dynamodb:PutItem", "dynamodb:UpdateItem", "dynamodb:BatchWriteItem"];
    let (actions, on): (Vec<&str>, Value) = match name {
        "DynamoDBCrudPolicy" => ([READ, WRITE, &["dynamodb:DeleteItem", "dynamodb:ConditionCheckItem"]].concat(), table()),
        "DynamoDBReadPolicy" => (READ.to_vec(), table()),
        "DynamoDBWritePolicy" => (WRITE.to_vec(), table()),
        "DynamoDBStreamReadPolicy" => (vec!["dynamodb:DescribeStream", "dynamodb:GetRecords", "dynamodb:GetShardIterator", "dynamodb:ListStreams"], json!({"Fn::Sub": ["arn:${AWS::Partition}:dynamodb:${AWS::Region}:${AWS::AccountId}:table/${t}/stream/${s}", {"t": a["TableName"], "s": a["StreamName"]}]})),
        "S3ReadPolicy" => (vec!["s3:GetObject", "s3:ListBucket", "s3:GetBucketLocation", "s3:GetObjectVersion", "s3:GetLifecycleConfiguration"], bucket()),
        "S3WritePolicy" => (vec!["s3:PutObject", "s3:PutObjectAcl", "s3:PutLifecycleConfiguration"], bucket()),
        "S3CrudPolicy" => (vec!["s3:GetObject", "s3:ListBucket", "s3:GetBucketLocation", "s3:GetObjectVersion", "s3:PutObject", "s3:PutObjectAcl", "s3:GetLifecycleConfiguration", "s3:PutLifecycleConfiguration", "s3:DeleteObject"], bucket()),
        "SQSSendMessagePolicy" => (vec!["sqs:SendMessage*"], arn("sqs", "", "QueueName")),
        "SQSPollerPolicy" => (vec!["sqs:ChangeMessageVisibility", "sqs:ChangeMessageVisibilityBatch", "sqs:DeleteMessage", "sqs:DeleteMessageBatch", "sqs:GetQueueAttributes", "sqs:ReceiveMessage"], arn("sqs", "", "QueueName")),
        "SNSPublishMessagePolicy" => (vec!["sns:Publish"], arn("sns", "", "TopicName")),
        "SNSCrudPolicy" => (vec!["sns:ListSubscriptionsByTopic", "sns:CreateTopic", "sns:SetTopicAttributes", "sns:Subscribe", "sns:Publish"], arn("sns", "", "TopicName")),
        "LambdaInvokePolicy" => (vec!["lambda:InvokeFunction"], arn("lambda", "function:", "FunctionName")),
        "StepFunctionsExecutionPolicy" => (vec!["states:StartExecution"], arn("states", "stateMachine:", "StateMachineName")),
        "EventBridgePutEventsPolicy" => (vec!["events:PutEvents"], arn("events", "event-bus/", "EventBusName")),
        "SSMParameterReadPolicy" => (vec!["ssm:GetParameters", "ssm:GetParameter", "ssm:GetParametersByPath", "ssm:DescribeParameters"], arn("ssm", "parameter/", "ParameterName")),
        "SSMParameterWithSlashPrefixReadPolicy" => (vec!["ssm:GetParameters", "ssm:GetParameter", "ssm:GetParametersByPath", "ssm:DescribeParameters"], arn("ssm", "parameter", "ParameterName")),
        "AWSSecretsManagerGetSecretValuePolicy" => (vec!["secretsmanager:GetSecretValue"], a["SecretArn"].clone()),
        "KMSDecryptPolicy" => (vec!["kms:Decrypt"], arn("kms", "key/", "KeyId")),
        "KMSEncryptPolicy" => (vec!["kms:Encrypt"], arn("kms", "key/", "KeyId")),
        "CloudWatchPutMetricPolicy" => (vec!["cloudwatch:PutMetricData"], json!("*")),
        "EcsRunTaskPolicy" => (vec!["ecs:RunTask"], arn("ecs", "task-definition/", "TaskDefinition")),
        n => return Err(format!("the policy template {n} is not implemented by this emulator yet. Write the policy out instead")),
    };
    Ok(json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": actions, "Resource": on}]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sam(r: Value) -> Result<Value> {
        expand(json!({"Transform": "AWS::Serverless-2016-10-31", "Globals": {"Function": {"Timeout": 9, "Environment": {"Variables": {"A": "1"}}}}, "Resources": r, "Outputs": {"V": {"Value": {"Ref": "F.Version"}}}}), "us-east-1")
    }
    #[test]
    fn a_function_with_an_api() {
        let t = sam(json!({"F": {"Type": "AWS::Serverless::Function", "Properties": {"InlineCode": "x", "Runtime": "python3.13", "Handler": "index.h", "AutoPublishAlias": "live", "Environment": {"Variables": {"B": "2"}}, "Policies": [{"DynamoDBCrudPolicy": {"TableName": "t"}}, "ReadOnlyAccess"],
            "Events": {"Get": {"Type": "Api", "Properties": {"Path": "/users/{id}", "Method": "get"}}, "Web": {"Type": "HttpApi"}, "Tick": {"Type": "Schedule", "Properties": {"Schedule": "rate(1 day)"}}}}}})).unwrap();
        let r = &t["Resources"];
        assert_eq!(r["F"]["Properties"]["Environment"]["Variables"], json!({"A": "1", "B": "2"}));
        assert_eq!(r["F"]["Properties"]["Timeout"], 9);
        for k in ["FRole", "FAliaslive", "ServerlessRestApi", "ServerlessRestApiProdStage", "ServerlessRestApiMethodGETUsersId", "FGetPermissionProd", "ServerlessHttpApi", "ServerlessHttpApiApiGatewayDefaultStage", "FWebRoute", "FTick", "FTickPermission"] {
            assert!(r[k]["Type"].is_string(), "{k} is missing");
        }
        assert_eq!(r["FWebRoute"]["Properties"]["RouteKey"], "$default");
        assert!(t["Outputs"]["V"]["Value"]["Ref"].as_str().unwrap().starts_with("FVersion"));
        assert!(!t.to_string().contains("AWS::Serverless::"));
    }
    #[test]
    fn what_is_not_built_is_refused() {
        for (r, why) in [
            (json!({"A": {"Type": "AWS::Serverless::Api", "Properties": {"StageName": "x", "DefinitionBody": {}}}}), "DefinitionBody"),
            (json!({"A": {"Type": "AWS::Serverless::GraphQLApi", "Properties": {}}}), "GraphQLApi"),
            (json!({"F": {"Type": "AWS::Serverless::Function", "Properties": {"InlineCode": "x", "Events": {"K": {"Type": "Kinesis"}}}}}), "Kinesis"),
            (json!({"F": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "./src"}}}), "sam deploy"),
        ] { let e = sam(r).unwrap_err(); assert!(e.contains(why), "{e}"); }
    }
}
