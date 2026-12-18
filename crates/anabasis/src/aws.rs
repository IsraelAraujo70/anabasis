//! Native HTTP JSON-RPC client with AWS Signature Version 4 (SigV4) for
//! DynamoDB and SQS against loopback endpoints (LocalStack, DynamoDB Local, etc.).
//!
//! Built directly on `ureq`, `hmac`, and `sha2` with zero additional crates.
//! Enforces loopback-only endpoints by default via [`crate::env_guard::validate_service_url`].

use std::collections::BTreeMap;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use hmac::{Hmac, Mac};
use serde_json::{Map, Number, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{AwsConfig, EnvGuardConfig};
use crate::env_guard;
use crate::lifecycle::SlotContext;
use crate::redact::{self, MAX_SHOWN, marked};
use crate::runner::MAX_RESPONSE_BYTES;
use crate::spec::{DynamodbAction, DynamodbReadAction, SqsAction};

const AMZ_JSON_CONTENT_TYPE: &str = "application/x-amz-json-1.0";

/// Resolved runtime AWS configuration (after slot/container template expansion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAwsConfig {
    pub endpoint: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub table_prefix: Option<String>,
}

impl ResolvedAwsConfig {
    /// Renders `AwsConfig` templates (`{{containers.<name>.url}}`, `{{random_uuid}}`,
    /// `{{run_id}}`, `{{slot}}`, etc.) and enforces loopback safety unless relaxed.
    pub fn resolve(
        cfg: &AwsConfig,
        ctx: &SlotContext,
        env_guard_cfg: &EnvGuardConfig,
    ) -> Result<Self> {
        let empty = BTreeMap::new();
        let endpoint = ctx
            .render_template(&cfg.endpoint, "", &empty)
            .context("aws.endpoint template")?
            .trim_end_matches('/')
            .to_string();
        env_guard::validate_service_url(&endpoint, env_guard_cfg).context("aws.endpoint")?;

        let table_prefix = cfg
            .table_prefix
            .as_deref()
            .map(|p| ctx.render_template(p, "", &empty))
            .transpose()
            .context("aws.table_prefix template")?;

        Ok(Self {
            endpoint,
            region: cfg.region.clone(),
            access_key_id: cfg.access_key_id.clone(),
            secret_access_key: cfg.secret_access_key.clone(),
            table_prefix,
        })
    }

    /// Resolves a DynamoDB table name, prepending `table_prefix` unless `no_prefix` is true.
    pub fn resolve_table_name(&self, table: &str, no_prefix: bool) -> String {
        if no_prefix {
            return table.to_string();
        }
        match &self.table_prefix {
            Some(prefix) => format!("{prefix}{table}"),
            None => table.to_string(),
        }
    }
}

/// Output of AWS SigV4 request signing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    pub amz_date: String,
    pub content_sha256: String,
    pub signed_headers: String,
    pub signature: String,
    pub authorization: String,
}

/// Formats `unix_secs` as an AWS SigV4 UTC timestamp (`YYYYMMDDTHHMMSSZ`) using
/// Howard Hinnant's `civil_from_days` algorithm.
pub fn format_amz_date(unix_secs: u64) -> String {
    let (days, rem) = ((unix_secs / 86_400) as i64, unix_secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as hmac::digest::KeyInit>::new_from_slice(key)
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Computes an AWS Signature Version 4 `Authorization` header deterministically at
/// `amz_date` (`YYYYMMDDTHHMMSSZ`).
#[allow(clippy::too_many_arguments)]
pub fn sign_request_at(
    method: &str,
    canonical_uri: &str,
    canonical_querystring: &str,
    host_header: &str,
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    service: &str,
    region: &str,
    access_key_id: &str,
    secret_access_key: &str,
    amz_date: &str,
    include_content_sha256_header: bool,
) -> SignedHeaders {
    let date_stamp = amz_date.get(..8).unwrap_or(amz_date);
    let payload_hash = sha256_hex(payload);

    let mut headers_map: BTreeMap<String, String> = BTreeMap::new();
    headers_map.insert("host".to_string(), host_header.trim().to_string());
    headers_map.insert("x-amz-date".to_string(), amz_date.trim().to_string());
    if include_content_sha256_header {
        headers_map.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
    }
    for (k, v) in extra_headers {
        headers_map.insert(k.to_ascii_lowercase(), v.trim().to_string());
    }

    let mut canonical_headers = String::new();
    let mut signed_keys = Vec::with_capacity(headers_map.len());
    for (k, v) in &headers_map {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_keys.push(k.as_str());
    }
    let signed_headers = signed_keys.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_querystring}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(
        format!("AWS4{secret_access_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key_id}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    SignedHeaders {
        amz_date: amz_date.to_string(),
        content_sha256: payload_hash,
        signed_headers,
        signature,
        authorization,
    }
}

/// Extracts `host[:port]` from an HTTP(S) endpoint URL for SigV4 `host` header signing.
pub fn extract_host_header(endpoint: &str) -> Result<String> {
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .ok_or_else(|| anyhow!("AWS endpoint '{endpoint}' must start with http:// or https://"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        bail!("AWS endpoint '{endpoint}' is missing a host");
    }
    Ok(authority.to_string())
}

// -----------------------------------------------------------------------------
// DynamoDB AttributeValue Unmarshaling
// -----------------------------------------------------------------------------

/// Unmarshals a single DynamoDB `AttributeValue` JSON object (`{"S":...}`, `{"N":...}`,
/// `{"BOOL":...}`, `{"NULL":true}`, `{"M":{...}}`, `{"L":[...]}`, `{"SS":[...]}`,
/// `{"NS":[...]}`, `{"B":...}`, `{"BS":[...]}`) into clean plain JSON.
pub fn unmarshal_attribute_value(val: &Value) -> Value {
    let Some(map) = val.as_object() else {
        return val.clone();
    };
    if map.len() != 1 {
        return Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), unmarshal_attribute_value(v)))
                .collect(),
        );
    }
    let Some((tag, inner)) = map.iter().next() else {
        return Value::Null;
    };
    match tag.as_str() {
        "S" => inner.clone(),
        "N" => inner
            .as_str()
            .map(parse_dynamodb_number)
            .unwrap_or_else(|| inner.clone()),
        "BOOL" => inner.clone(),
        "NULL" => {
            if inner.as_bool() == Some(true) {
                Value::Null
            } else {
                inner.clone()
            }
        }
        "M" => match inner.as_object() {
            Some(obj) => unmarshal_item(obj),
            None => inner.clone(),
        },
        "L" => match inner.as_array() {
            Some(items) => Value::Array(items.iter().map(unmarshal_attribute_value).collect()),
            None => inner.clone(),
        },
        "SS" | "BS" => inner.clone(),
        "NS" => match inner.as_array() {
            Some(items) => Value::Array(
                items
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(parse_dynamodb_number)
                            .unwrap_or_else(|| v.clone())
                    })
                    .collect(),
            ),
            None => inner.clone(),
        },
        "B" => inner.clone(),
        _ => val.clone(),
    }
}

fn parse_dynamodb_number(s: &str) -> Value {
    if let Ok(i) = s.parse::<i64>() {
        return Value::Number(Number::from(i));
    }
    if let Ok(u) = s.parse::<u64>() {
        return Value::Number(Number::from(u));
    }
    if let Ok(f) = s.parse::<f64>()
        && let Some(n) = Number::from_f64(f)
    {
        return Value::Number(n);
    }
    Value::String(s.to_string())
}

/// Unmarshals a DynamoDB item map (`{ attr: AttributeValue }`) into a plain JSON object.
pub fn unmarshal_item(item: &Map<String, Value>) -> Value {
    let out: Map<String, Value> = item
        .iter()
        .map(|(k, v)| (k.clone(), unmarshal_attribute_value(v)))
        .collect();
    Value::Object(out)
}

/// Unmarshals DynamoDB response payloads (`Item`, `Items`, `Attributes`, `LastEvaluatedKey`)
/// while preserving top-level metadata (`Count`, `ScannedCount`, etc.).
pub fn unmarshal_dynamodb_response(val: &Value) -> Value {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    let mut out = obj.clone();
    for field in ["Item", "Attributes", "LastEvaluatedKey"] {
        if let Some(Value::Object(map)) = out.get(field) {
            let unmarshaled = unmarshal_item(map);
            out.insert(field.to_string(), unmarshaled);
        }
    }
    if let Some(Value::Array(items)) = out.get("Items") {
        let converted: Vec<Value> = items
            .iter()
            .map(|entry| match entry.as_object() {
                Some(m) => unmarshal_item(m),
                None => entry.clone(),
            })
            .collect();
        out.insert("Items".to_string(), Value::Array(converted));
    }
    Value::Object(out)
}

// -----------------------------------------------------------------------------
// JSON-RPC Transport (DynamoDB & SQS)
// -----------------------------------------------------------------------------

fn send_aws_json_rpc(
    agent: &ureq::Agent,
    aws: &ResolvedAwsConfig,
    env_guard_cfg: &EnvGuardConfig,
    service: &str,
    target: &str,
    body: &Value,
) -> Result<Value> {
    env_guard::validate_service_url(&aws.endpoint, env_guard_cfg)
        .context("AWS endpoint safety check")?;

    let host = extract_host_header(&aws.endpoint)?;
    let url = format!("{}/", aws.endpoint.trim_end_matches('/'));
    let payload_bytes = serde_json::to_vec(body).context("failed to serialize AWS JSON payload")?;

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let amz_date = format_amz_date(now_secs);

    let signed = sign_request_at(
        "POST",
        "/",
        "",
        &host,
        &[
            ("content-type", AMZ_JSON_CONTENT_TYPE),
            ("x-amz-target", target),
        ],
        &payload_bytes,
        service,
        &aws.region,
        &aws.access_key_id,
        &aws.secret_access_key,
        &amz_date,
        true,
    );

    let response = agent
        .post(&url)
        .set("host", &host)
        .set("content-type", AMZ_JSON_CONTENT_TYPE)
        .set("x-amz-target", target)
        .set("x-amz-date", &signed.amz_date)
        .set("x-amz-content-sha256", &signed.content_sha256)
        .set("authorization", &signed.authorization)
        .send_bytes(&payload_bytes);

    let response = match response {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => bail!("AWS {service} request ({target}) to {url} failed: {e}"),
    };

    let status = response.status();
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read AWS {service} response from {url}"))?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        bail!("AWS {service} response exceeded {MAX_RESPONSE_BYTES} byte cap");
    }

    let parsed: Value = if bytes.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };

    if !(200..300).contains(&status) {
        let err_type = parsed
            .get("__type")
            .and_then(Value::as_str)
            .unwrap_or("AwsError");
        let err_msg = parsed
            .get("message")
            .or_else(|| parsed.get("Message"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| parsed.to_string());
        let clean = redact::text(&marked(&err_msg, MAX_SHOWN), &[]);
        bail!("AWS {service} {target} returned HTTP {status} ({err_type}): {clean}");
    }

    Ok(parsed)
}

pub fn dynamodb_target(action: DynamodbAction) -> &'static str {
    match action {
        DynamodbAction::GetItem => "DynamoDB_20120810.GetItem",
        DynamodbAction::Query => "DynamoDB_20120810.Query",
        DynamodbAction::Scan => "DynamoDB_20120810.Scan",
        DynamodbAction::PutItem => "DynamoDB_20120810.PutItem",
        DynamodbAction::UpdateItem => "DynamoDB_20120810.UpdateItem",
        DynamodbAction::DeleteItem => "DynamoDB_20120810.DeleteItem",
    }
}

pub fn dynamodb_read_to_action(action: DynamodbReadAction) -> DynamodbAction {
    match action {
        DynamodbReadAction::GetItem => DynamodbAction::GetItem,
        DynamodbReadAction::Query => DynamodbAction::Query,
        DynamodbReadAction::Scan => DynamodbAction::Scan,
    }
}

/// Executes a DynamoDB JSON-RPC request and returns `(sent_evidence, response_json)`.
#[allow(clippy::too_many_arguments)]
pub fn call_dynamodb(
    agent: &ureq::Agent,
    aws: &ResolvedAwsConfig,
    env_guard_cfg: &EnvGuardConfig,
    action: DynamodbAction,
    table: &str,
    no_prefix: bool,
    consistent_read: bool,
    unmarshal: bool,
    payload: &Value,
) -> Result<(Value, Value)> {
    let mut body = payload
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("dynamodb payload must be a JSON object"))?;

    let resolved_table = aws.resolve_table_name(table, no_prefix);
    body.insert(
        "TableName".to_string(),
        Value::String(resolved_table.clone()),
    );

    if matches!(
        action,
        DynamodbAction::GetItem | DynamodbAction::Query | DynamodbAction::Scan
    ) && consistent_read
        && !body.contains_key("ConsistentRead")
    {
        body.insert("ConsistentRead".to_string(), Value::Bool(true));
    }

    let target = dynamodb_target(action);
    let body_val = Value::Object(body);
    let sent = json!({
        "endpoint": aws.endpoint,
        "region": aws.region,
        "target": target,
        "table": resolved_table,
        "unmarshal": unmarshal,
        "payload": body_val,
    });

    let raw = send_aws_json_rpc(agent, aws, env_guard_cfg, "dynamodb", target, &body_val)?;
    let result = if unmarshal {
        unmarshal_dynamodb_response(&raw)
    } else {
        raw
    };
    Ok((sent, result))
}

pub fn sqs_target(action: SqsAction) -> &'static str {
    match action {
        SqsAction::GetQueueUrl => "AmazonSQS.GetQueueUrl",
        SqsAction::GetQueueAttributes => "AmazonSQS.GetQueueAttributes",
        SqsAction::SendMessage => "AmazonSQS.SendMessage",
        SqsAction::ReceiveMessage => "AmazonSQS.ReceiveMessage",
        SqsAction::PurgeQueue => "AmazonSQS.PurgeQueue",
    }
}

/// Executes an SQS JSON-RPC (`AmazonSQS.*`) request and returns `(sent_evidence, response_json)`.
#[allow(clippy::too_many_arguments)]
pub fn call_sqs(
    agent: &ureq::Agent,
    aws: &ResolvedAwsConfig,
    env_guard_cfg: &EnvGuardConfig,
    action: SqsAction,
    queue: Option<&str>,
    queue_url: Option<&str>,
    payload: &Value,
) -> Result<(Value, Value)> {
    let mut body = payload
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("sqs payload must be a JSON object"))?;

    match action {
        SqsAction::GetQueueUrl => {
            if let Some(q) = queue
                && !body.contains_key("QueueName")
            {
                body.insert("QueueName".to_string(), Value::String(q.to_string()));
            }
        }
        SqsAction::GetQueueAttributes
        | SqsAction::SendMessage
        | SqsAction::ReceiveMessage
        | SqsAction::PurgeQueue => {
            if let Some(url) = queue_url {
                body.insert("QueueUrl".to_string(), Value::String(url.to_string()));
            } else if let Some(q) = queue
                && !body.contains_key("QueueUrl")
            {
                // Resolve QueueName -> QueueUrl automatically via GetQueueUrl.
                let lookup_body = json!({ "QueueName": q });
                let lookup_resp = send_aws_json_rpc(
                    agent,
                    aws,
                    env_guard_cfg,
                    "sqs",
                    "AmazonSQS.GetQueueUrl",
                    &lookup_body,
                )
                .with_context(|| format!("failed to resolve SQS queue '{q}'"))?;
                let resolved_url = lookup_resp
                    .get("QueueUrl")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        anyhow!("SQS GetQueueUrl for '{q}' did not return a QueueUrl string")
                    })?;
                body.insert(
                    "QueueUrl".to_string(),
                    Value::String(resolved_url.to_string()),
                );
            }

            if action == SqsAction::GetQueueAttributes && !body.contains_key("AttributeNames") {
                body.insert("AttributeNames".to_string(), json!(["All"]));
            }

            if action == SqsAction::SendMessage
                && let Some(msg_body) = body.get("MessageBody")
                && !msg_body.is_string()
            {
                let as_str = serde_json::to_string(msg_body)?;
                body.insert("MessageBody".to_string(), Value::String(as_str));
            }
        }
    }

    let target = sqs_target(action);
    let body_val = Value::Object(body);
    let sent = json!({
        "endpoint": aws.endpoint,
        "region": aws.region,
        "target": target,
        "queue": queue,
        "queue_url": queue_url,
        "payload": body_val,
    });

    let result = send_aws_json_rpc(agent, aws, env_guard_cfg, "sqs", target, &body_val)?;
    Ok((sent, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    #[test]
    fn format_amz_date_matches_known_utc_instants() {
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        // 2015-08-30T12:36:00Z (AWS SigV4 test suite timestamp)
        assert_eq!(format_amz_date(1_440_938_160), "20150830T123600Z");
        // Leap day: 2024-02-29T23:59:59Z
        assert_eq!(format_amz_date(1_709_251_199), "20240229T235959Z");
    }

    #[test]
    fn sigv4_matches_official_aws_get_vanilla_test_vector() {
        // Official AWS SigV4 test suite: get-vanilla
        let signed = sign_request_at(
            "GET",
            "/",
            "",
            "example.amazonaws.com",
            &[],
            b"",
            "service",
            "us-east-1",
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20150830T123600Z",
            false,
        );
        assert_eq!(signed.signed_headers, "host;x-amz-date");
        assert_eq!(
            signed.signature,
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn sigv4_dynamodb_signing_is_deterministic() {
        let body = br#"{"TableName":"wallets","Key":{"id":{"S":"w1"}}}"#;
        let a = sign_request_at(
            "POST",
            "/",
            "",
            "127.0.0.1:4566",
            &[
                ("content-type", AMZ_JSON_CONTENT_TYPE),
                ("x-amz-target", "DynamoDB_20120810.GetItem"),
            ],
            body,
            "dynamodb",
            "us-east-1",
            "test",
            "test",
            "20260101T000000Z",
            true,
        );
        let b = sign_request_at(
            "POST",
            "/",
            "",
            "127.0.0.1:4566",
            &[
                ("x-amz-target", "DynamoDB_20120810.GetItem"),
                ("content-type", AMZ_JSON_CONTENT_TYPE),
            ],
            body,
            "dynamodb",
            "us-east-1",
            "test",
            "test",
            "20260101T000000Z",
            true,
        );
        assert_eq!(a, b);
        assert_eq!(
            a.signed_headers,
            "content-type;host;x-amz-content-sha256;x-amz-date;x-amz-target"
        );
        assert_eq!(a.signature.len(), 64);
    }

    #[test]
    fn unmarshals_all_dynamodb_attribute_value_types() {
        let wire = json!({
            "Item": {
                "id": { "S": "wallet-1" },
                "available": { "N": "5" },
                "negative": { "N": "-12" },
                "rate": { "N": "1.25" },
                "active": { "BOOL": true },
                "deletedAt": { "NULL": true },
                "tags": { "SS": ["vip", "br"] },
                "scores": { "NS": ["10", "20"] },
                "raw": { "B": "aGVsbG8=" },
                "meta": {
                    "M": {
                        "flow": { "S": "PIX" },
                        "closed": { "BOOL": false }
                    }
                },
                "history": {
                    "L": [
                        { "S": "open" },
                        { "M": { "amount": { "N": "2" } } }
                    ]
                }
            }
        });
        let plain = unmarshal_dynamodb_response(&wire);
        assert_eq!(
            plain,
            json!({
                "Item": {
                    "id": "wallet-1",
                    "available": 5,
                    "negative": -12,
                    "rate": 1.25,
                    "active": true,
                    "deletedAt": null,
                    "tags": ["vip", "br"],
                    "scores": [10, 20],
                    "raw": "aGVsbG8=",
                    "meta": {
                        "flow": "PIX",
                        "closed": false
                    },
                    "history": [
                        "open",
                        { "amount": 2 }
                    ]
                }
            })
        );
    }

    struct MockAwsServer {
        port: u16,
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        recorded: Arc<Mutex<Vec<(String, String, Value)>>>,
    }

    impl MockAwsServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
        {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();

            let shutdown = Arc::new(AtomicBool::new(false));
            let stop = shutdown.clone();
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let rec = recorded.clone();
            let handler = Arc::new(handler);

            let handle = std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let h = handler.clone();
                            let r = rec.clone();
                            std::thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let mut reader = BufReader::new(stream.try_clone().unwrap());
                                let mut req_line = String::new();
                                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                                    return;
                                }
                                let mut content_len = 0usize;
                                let mut target = String::new();
                                let mut auth = String::new();
                                loop {
                                    let mut line = String::new();
                                    if reader.read_line(&mut line).unwrap_or(0) == 0
                                        || line == "\r\n"
                                    {
                                        break;
                                    }
                                    if let Some((k, v)) = line.split_once(':') {
                                        let kl = k.trim().to_ascii_lowercase();
                                        let vt = v.trim().to_string();
                                        match kl.as_str() {
                                            "content-length" => {
                                                content_len = vt.parse().unwrap_or(0);
                                            }
                                            "x-amz-target" => target = vt,
                                            "authorization" => auth = vt,
                                            _ => {}
                                        }
                                    }
                                }
                                let mut body_bytes = vec![0u8; content_len];
                                if content_len > 0 {
                                    let _ = reader.read_exact(&mut body_bytes);
                                }
                                let body: Value =
                                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                                r.lock().unwrap().push((
                                    target.clone(),
                                    auth.clone(),
                                    body.clone(),
                                ));
                                let (status, resp_json) = h(&target, &body);
                                let resp_text = resp_json.to_string();
                                let raw = format!(
                                    "HTTP/1.1 {status} OK\r\nContent-Type: application/x-amz-json-1.0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_text}",
                                    resp_text.len()
                                );
                                let _ = stream.write_all(raw.as_bytes());
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                shutdown,
                handle: Some(handle),
                recorded,
            }
        }
    }

    impl Drop for MockAwsServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn dynamodb_get_item_query_and_sqs_send_and_get_attributes_against_mock_server() {
        let srv = MockAwsServer::start(|target, body| match target {
            "DynamoDB_20120810.GetItem" => (
                200,
                json!({
                    "Item": {
                        "id": { "S": body["Key"]["id"]["S"].as_str().unwrap_or("") },
                        "balance": { "N": "100" },
                        "active": { "BOOL": true }
                    }
                }),
            ),
            "DynamoDB_20120810.Query" => (
                200,
                json!({
                    "Count": 1,
                    "Items": [
                        { "pk": { "S": "a1" }, "amount": { "N": "50" } }
                    ]
                }),
            ),
            "AmazonSQS.GetQueueUrl" => (
                200,
                json!({
                    "QueueUrl": format!("http://127.0.0.1:4566/000000000000/{}", body["QueueName"].as_str().unwrap_or(""))
                }),
            ),
            "AmazonSQS.SendMessage" => (
                200,
                json!({
                    "MessageId": "msg-001",
                    "MD5OfMessageBody": "abc"
                }),
            ),
            "AmazonSQS.GetQueueAttributes" => (
                200,
                json!({
                    "Attributes": {
                        "ApproximateNumberOfMessages": "1",
                        "FifoQueue": "true"
                    }
                }),
            ),
            other => (400, json!({ "__type": "UnknownAction", "message": other })),
        });

        let aws = ResolvedAwsConfig {
            endpoint: format!("http://127.0.0.1:{}", srv.port),
            region: "us-east-1".to_string(),
            access_key_id: "test".to_string(),
            secret_access_key: "test".to_string(),
            table_prefix: Some("t1_".to_string()),
        };
        let guard = EnvGuardConfig::default();
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .redirects(0)
            .build();

        // 1. DynamoDB GetItem (with prefix + consistent_read + unmarshal)
        let (_, get_resp) = call_dynamodb(
            &agent,
            &aws,
            &guard,
            DynamodbAction::GetItem,
            "wallets",
            false,
            true,
            true,
            &json!({ "Key": { "id": { "S": "w1" } } }),
        )
        .unwrap();
        assert_eq!(get_resp["Item"]["id"], "w1");
        assert_eq!(get_resp["Item"]["balance"], 100);
        assert_eq!(get_resp["Item"]["active"], true);

        // 2. DynamoDB Query
        let (_, query_resp) = call_dynamodb(
            &agent,
            &aws,
            &guard,
            DynamodbAction::Query,
            "bids",
            true,
            true,
            true,
            &json!({ "KeyConditionExpression": "pk = :pk" }),
        )
        .unwrap();
        assert_eq!(query_resp["Count"], 1);
        assert_eq!(query_resp["Items"][0]["amount"], 50);

        // 3. SQS SendMessage (resolves queue name -> QueueUrl automatically)
        let (_, send_resp) = call_sqs(
            &agent,
            &aws,
            &guard,
            SqsAction::SendMessage,
            Some("auctions.fifo"),
            None,
            &json!({
                "MessageBody": { "auctionId": "a1" },
                "MessageGroupId": "a1",
                "MessageDeduplicationId": "dedup-1"
            }),
        )
        .unwrap();
        assert_eq!(send_resp["MessageId"], "msg-001");

        // 4. SQS GetQueueAttributes
        let (_, attr_resp) = call_sqs(
            &agent,
            &aws,
            &guard,
            SqsAction::GetQueueAttributes,
            None,
            Some("http://127.0.0.1:4566/000000000000/auctions.fifo"),
            &json!({}),
        )
        .unwrap();
        assert_eq!(attr_resp["Attributes"]["ApproximateNumberOfMessages"], "1");

        // Verify SigV4 Authorization headers & prefixed table name were sent on the wire.
        let calls = srv.recorded.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0].0, "DynamoDB_20120810.GetItem");
        assert!(calls[0].1.starts_with("AWS4-HMAC-SHA256 Credential=test/"));
        assert!(calls[0].1.contains("/us-east-1/dynamodb/aws4_request"));
        assert_eq!(calls[0].2["TableName"], "t1_wallets");
        assert_eq!(calls[0].2["ConsistentRead"], true);
        assert_eq!(calls[1].2["TableName"], "bids"); // no_prefix = true
        assert_eq!(calls[3].0, "AmazonSQS.SendMessage");
        assert!(calls[3].1.contains("/us-east-1/sqs/aws4_request"));
        assert_eq!(calls[3].2["MessageGroupId"], "a1");
        assert_eq!(calls[4].2["AttributeNames"], json!(["All"]));

        // 5. Rejects non-loopback endpoint by default.
        let remote = ResolvedAwsConfig {
            endpoint: "https://dynamodb.us-east-1.amazonaws.com".to_string(),
            ..aws
        };
        assert!(
            call_dynamodb(
                &agent,
                &remote,
                &guard,
                DynamodbAction::GetItem,
                "wallets",
                false,
                true,
                true,
                &json!({}),
            )
            .is_err()
        );
    }
}
