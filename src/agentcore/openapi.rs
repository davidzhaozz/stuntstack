//! Turns an OpenAPI 3 description into tools.
use serde_json::{Map, Value, json};

type Out<T> = std::result::Result<T, String>;

pub fn tools(source: &str) -> Out<Vec<Value>> {
    let doc: Value = serde_json::from_str(source).or_else(|_| serde_yaml_ng::from_str(source)).map_err(|e| format!("The OpenAPI schema is neither valid JSON nor valid YAML: {e}"))?;
    if !doc["openapi"].as_str().is_some_and(|v| v.starts_with("3.0") || v.starts_with("3.1")) { return Err("Only OpenAPI versions 3.0 and 3.1 are supported".into()) }
    let mut out = vec![];
    for (path, item) in doc["paths"].as_object().into_iter().flatten() {
        for method in ["get", "put", "post", "delete", "patch", "head", "options"] {
            let op = &item[method];
            if op.is_null() { continue }
            let at = format!("{} {path}", method.to_uppercase());
            let name = op["operationId"].as_str().ok_or(format!("{at} needs an operationId"))?;
            let servers = [op, item, &doc].into_iter().find_map(|x| x["servers"].get(0)).ok_or("The OpenAPI schema needs a server")?;
            let mut server = servers["url"].as_str().unwrap_or("").to_string();
            for (k, v) in servers["variables"].as_object().into_iter().flatten() { server = server.replace(&format!("{{{k}}}"), v["default"].as_str().unwrap_or("")) }
            if !server.starts_with("http://") && !server.starts_with("https://") { return Err(format!("The server address {server:?} must start with http:// or https://")) }

            let (mut props, mut need, mut place) = (Map::new(), vec![], Map::new());
            // An operation's own parameter replaces the one all of the path share.
            for p in item["parameters"].as_array().into_iter().flatten().chain(op["parameters"].as_array().into_iter().flatten()) {
                let p = follow(&doc, p)?;
                let (Some(k), Some(place_of)) = (p["name"].as_str(), p["in"].as_str()) else { return Err(format!("A parameter of {at} needs name and in")) };
                if place_of == "cookie" { return Err(format!("{at} has a cookie parameter, which is not supported")) }
                let mut s = plain(&doc, &p["schema"], 0)?;
                if !p["description"].is_null() { s["description"] = p["description"].clone() }
                props.insert(k.into(), s);
                place.insert(k.into(), json!(place_of));
                if (p["required"] == true || place_of == "path") && !need.contains(&json!(k)) { need.push(json!(k)) }
            }
            let mut how = json!({"method": method.to_uppercase(), "path": path, "server": server});
            let body = follow(&doc, &op["requestBody"])?;
            if !body.is_null() {
                let s = body["content"].as_object().and_then(|c| c.iter().find(|(k, _)| k.split(';').next() == Some("application/json"))).ok_or(format!("{at} must take a body of type application/json"))?.1;
                let s = plain(&doc, &s["schema"], 0)?;
                how["body"] = json!(body["required"] == true);
                if let Some(o) = s["properties"].as_object() {
                    for (k, v) in o { if place.contains_key(k) { return Err(format!("{at} has both a parameter and a body field named {k}")) } props.insert(k.clone(), v.clone()); place.insert(k.clone(), json!("body")); }
                    if body["required"] == true { need.extend(s["required"].as_array().into_iter().flatten().cloned()) }
                } else {
                    how["whole"] = json!(true);
                    props.insert("body".into(), s);
                    place.insert("body".into(), json!("body"));
                    if body["required"] == true { need.push(json!("body")) }
                }
            }
            how["place"] = place.into();
            let about = [&op["description"], &op["summary"]].into_iter().find_map(Value::as_str).unwrap_or(&at).to_string();
            out.push(json!({"name": name, "description": about, "inputSchema": {"type": "object", "properties": props, "required": need}, "How": how}));
        }
    }
    if out.is_empty() { return Err("The OpenAPI schema describes no operations".into()) }
    Ok(out)
}

fn follow(doc: &Value, v: &Value) -> Out<Value> {
    let Some(r) = v["$ref"].as_str() else { return Ok(v.clone()) };
    r.strip_prefix('#').and_then(|p| doc.pointer(p)).cloned().ok_or(format!("The reference {r} leads nowhere"))
}
/// A schema without references, which tool lists cannot have.
fn plain(doc: &Value, v: &Value, deep: u8) -> Out<Value> {
    if deep > 20 { return Err("A schema refers to itself, which is not supported".into()) }
    let v = follow(doc, v)?;
    if !v["$ref"].is_null() { return plain(doc, &v, deep + 1) }
    if let Some(k) = ["oneOf", "anyOf", "allOf"].iter().find(|k| !v[**k].is_null()) { return Err(format!("{k} is not supported in tool schemas")) }
    let Some(o) = v.as_object() else { return Ok(json!({"type": "string"})) };
    let mut out = Map::new();
    for (k, x) in o {
        let x = match k.as_str() {
            "properties" => x.as_object().into_iter().flatten().map(|(k, x)| Ok((k.clone(), plain(doc, x, deep + 1)?))).collect::<Out<Map<_, _>>>()?.into(),
            "items" => plain(doc, x, deep + 1)?,
            "additionalProperties" if x.is_object() => plain(doc, x, deep + 1)?,
            "xml" | "example" | "discriminator" | "externalDocs" => continue,
            _ => x.clone(),
        };
        out.insert(k.clone(), x);
    }
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_yaml() {
        let t = tools("openapi: 3.0.0\nservers: [{url: 'http://x/{v}', variables: {v: {default: v1}}}]\npaths:\n  /pets/{id}:\n    parameters: [{name: id, in: path, schema: {type: integer}}]\n    post:\n      operationId: feed\n      summary: Feed a pet\n      requestBody: {required: true, content: {application/json: {schema: {$ref: '#/components/schemas/Food'}}}}\ncomponents: {schemas: {Food: {type: object, required: [grams], properties: {grams: {type: integer}}}}}\n").unwrap();
        assert_eq!(t[0]["inputSchema"], json!({"type": "object", "properties": {"id": {"type": "integer"}, "grams": {"type": "integer"}}, "required": ["id", "grams"]}));
        assert_eq!(t[0]["How"]["server"], "http://x/v1");
        assert!(tools("{\"openapi\": \"3.0.0\", \"servers\": [{\"url\": \"http://x\"}], \"paths\": {\"/\": {\"get\": {}}}}").unwrap_err().contains("operationId"));
    }
}
