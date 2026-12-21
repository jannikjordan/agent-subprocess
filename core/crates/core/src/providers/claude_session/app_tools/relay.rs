//! MCP startup mediation over the authenticated shim link.

use super::{Config, mismatch};
use crate::failure::{Failure, Result};
use crate::process::MAX_RECORD;
use crate::session::transport::Reader;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

fn malformed() -> Failure {
    Failure::protocol("The app MCP relay received an unexpected startup message.")
}

pub(super) async fn send(output: &mut (impl AsyncWrite + Unpin), frame: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(frame).map_err(|_| malformed())?;
    bytes.push(b'\n');
    if bytes.len() > MAX_RECORD {
        return Err(malformed().into());
    }
    output.write_all(&bytes).await?;
    Ok(())
}

async fn reply(
    out: &mut (impl AsyncWrite + Unpin),
    frame: &Value,
    policy: Option<&std::sync::Arc<super::Policy>>,
) -> Result<()> {
    if let Some(policy) = policy {
        send(&mut super::PolicyInput::new(out, policy.clone()), frame).await
    } else {
        send(out, frame).await
    }
}

pub(super) async fn startup(
    shim: impl AsyncRead + AsyncWrite + Unpin,
    mut upstream_in: impl AsyncWrite + Unpin,
    upstream_out: impl AsyncRead + Unpin,
    config: &Config,
    policy: Option<&std::sync::Arc<super::Policy>>,
    ready: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let (shim_in, mut shim_out) = tokio::io::split(shim);
    let mut shim = Reader::<_, Value>::with_limit(BufReader::new(shim_in), MAX_RECORD);
    let mut upstream = Reader::<_, Value>::with_limit(BufReader::new(upstream_out), MAX_RECORD);
    bootstrap(&mut shim, &mut shim_out, &mut upstream, &mut upstream_in, config, policy, None).await?;
    if policy.is_some() {
        tokio::select! {
            biased;
            _ = shim.next() => Err(malformed().into()),
            _ = upstream.next() => Err(malformed().into()),
            result = ready => result,
        }
    } else {
        ready.await
    }
}

pub(super) async fn bootstrap(
    shim: &mut Reader<impl tokio::io::AsyncBufRead + Unpin, Value>,
    shim_out: &mut (impl AsyncWrite + Unpin),
    upstream: &mut Reader<impl tokio::io::AsyncBufRead + Unpin, Value>,
    upstream_in: &mut (impl AsyncWrite + Unpin),
    config: &Config,
    policy: Option<&std::sync::Arc<super::Policy>>,
    identity: Option<&str>,
) -> Result<Value> {
    let mut negotiated = None;
    let mut server_info = Value::Null;
    for method in ["initialize", "notifications/initialized", "tools/list"] {
        let request = shim
            .next()
            .await
            .map_err(|_| malformed())?
            .ok_or_else(malformed)?;
        let frame = &request["frame"];
        if request["type"] != "mcp" || frame["method"] != method || frame["jsonrpc"] != "2.0" {
            return Err(malformed().into());
        }
        let id = frame.get("id");
        let params = frame.get("params");
        let valid_id =
            id.is_some_and(|id| id.is_i64() || crate::tool_inventory::label(id).is_some());
        let empty_params =
            params.is_none_or(|params| params.as_object().is_some_and(|m| m.is_empty()));
        let valid = match method {
            "initialize" => {
                valid_id
                    && params.and_then(Value::as_object).is_some_and(|params| {
                        params.keys().all(|key| {
                            matches!(
                                key.as_str(),
                                "protocolVersion" | "capabilities" | "clientInfo"
                            )
                        }) && crate::tool_inventory::label(&frame["params"]["protocolVersion"])
                            .is_some()
                            && frame["params"]["capabilities"].is_object()
                            && identified(&frame["params"]["clientInfo"])
                    })
            }
            "notifications/initialized" => id.is_none() && empty_params,
            _ => valid_id && empty_params,
        };
        if !valid {
            return Err(malformed().into());
        }
        if method == "initialize" {
            // The core mediates only tools. In particular it cannot advertise
            // Claude's roots or elicitation support to the upstream.
            let mut request = frame.clone();
            request["params"]["capabilities"] = json!({});
            send(upstream_in, &request).await?;
        } else {
            send(upstream_in, frame).await?;
        }
        let Some(id) = id else { continue };
        let mut response = upstream
            .next()
            .await
            .map_err(|_| malformed())?
            .ok_or_else(malformed)?;
        if response["jsonrpc"] != "2.0"
            || &response["id"] != id
            || response.get("method").is_some()
            || response.get("error").is_some()
            || !response["result"].is_object()
        {
            return Err(malformed().into());
        }
        if method == "initialize" {
            let result = &response["result"];
            let version = &result["protocolVersion"];
            if version != &frame["params"]["protocolVersion"]
                || !identified(&result["serverInfo"])
                || !result["capabilities"]["tools"].is_object()
                || result["capabilities"]
                    .as_object()
                    .is_none_or(|caps| caps.len() != 1)
            {
                return Err(malformed().into());
            }
            negotiated = Some(id.clone());
            if let Some(identity) = identity {
                response["result"]["serverInfo"]["name"] = json!(identity);
            }
            server_info = response["result"]["serverInfo"].clone();
        } else {
            if negotiated.as_ref() == Some(id) {
                return Err(malformed().into());
            }
            let tools = crate::tool_inventory::names(&response["result"]["tools"], |tool| {
                crate::tool_inventory::label(&tool["name"])
            })
            .ok_or_else(malformed)?;
            if response["result"].get("nextCursor").is_some()
                || !super::same_names(&tools, &config.allowed_tools)
            {
                return Err(mismatch(
                    "The raw upstream MCP inventory differs from the app allowlist.",
                )
                .into());
            }
        }
        reply(
            shim_out,
            &json!({"type":"mcp_reply","frame":response}),
            policy,
        )
        .await?;
    }
    Ok(server_info)
}

fn identified(value: &Value) -> bool {
    crate::tool_inventory::label(&value["name"]).is_some()
        && crate::tool_inventory::label(&value["version"]).is_some()
}

#[cfg(target_os = "linux")]
pub(super) async fn check_handoff(
    endpoint: super::shim::Endpoint,
    provider_spec: crate::process::Spec,
    config: &Config,
    policy: &std::sync::Arc<super::Policy>,
    stop: &crate::process::Stop,
    deadline: tokio::time::Instant,
) -> Result<()> {
    use crate::process::{self, StopReason};
    use tokio::sync::watch;

    let (halt, child_stop) = process::stop_channel();
    let (endpoint, listener, shim_config) = process::before_stop(
        process::bounded_fs(
            "app-shim-listen",
            deadline,
            "The app MCP listener could not start.",
            move || {
                let listener = endpoint
                    .listen()
                    .map_err(crate::failure::Error::into_failure)?;
                let config = endpoint
                    .config("app")
                    .map_err(crate::failure::Error::into_failure)?;
                Ok((endpoint, listener, config))
            },
        ),
        stop,
        deadline,
    )
    .await??;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let (publish_pid, mut pid) = watch::channel(0);
    let (startup_status, mut status) = watch::channel(false);
    let upstream_config = config.clone();
    let cwd = provider_spec.cwd.clone();
    let (admission, upstream_spec) = process::bounded_fs(
        "app-upstream-admit",
        deadline,
        "The upstream MCP executable could not be admitted.",
        move || super::upstream::LaunchAdmission::prepare(&upstream_config, &cwd),
    )
    .await?;
    let provider = super::shim::CLI_PID.scope(
        publish_pid,
        process::with_session_child(
            provider_spec,
            &child_stop,
            deadline,
            |input, output| async move {
                let mut input = super::PolicyInput::new(input, policy.clone());
                let mut output = Reader::<_, Value>::new(BufReader::new(output));
                send(
                    &mut input,
                    &super::codec::control("app-shim-init", "initialize"),
                )
                .await?;
                let mut expected = "app-shim-init".to_owned();
                let mut attempts = 0u32;
                while let Some(frame) = output.next().await.map_err(|_| malformed())? {
                    if frame["type"] != "control_response" {
                        if frame["type"] == "system" && frame["subtype"] != "init" {
                            continue;
                        }
                        return Err(malformed().into());
                    }
                    if frame["response"]["request_id"] != expected
                        || frame["response"]["subtype"] != "success"
                    {
                        return Err(malformed().into());
                    }
                    if expected == "app-shim-init" {
                        super::check_mode(&frame["response"]["response"])?;
                        if frame["response"]["response"]["current_permission_mode"] != "dontAsk" {
                            return Err(mismatch(
                                "Claude did not report the expected app shim permission mode.",
                            )
                            .into());
                        }
                        send(
                            &mut input,
                            &json!({"type":"control_request","request_id":"app-shim-config",
                            "request":{"subtype":"mcp_set_servers","servers":shim_config}}),
                        )
                        .await?;
                        expected = "app-shim-config".to_owned();
                    } else if expected == "app-shim-config" {
                        send(
                            &mut input,
                            &super::codec::control("app-shim-status", "mcp_status"),
                        )
                        .await?;
                        expected = "app-shim-status".to_owned();
                    } else {
                        let response = &frame["response"];
                        let body = &response["response"];
                        let inventory = crate::tool_inventory::ToolInventory::from_status(body)
                            .ok_or_else(malformed)?;
                        if super::status_matches(&inventory, config, false)? {
                            if crate::tool_inventory::label(&body["mcpServers"][0]["instanceId"])
                                .is_none()
                            {
                                return Err(super::unsupported(
                                    "Claude did not attest the app MCP server instance.",
                                )
                                .into());
                            }
                            startup_status.send_replace(true);
                            // No further frame grants authority on this startup-only route.
                            expected.clear();
                        } else {
                            attempts = attempts.checked_add(1).ok_or_else(malformed)?;
                            expected = format!("app-shim-status-{attempts}");
                            tokio::time::sleep(super::FIRST_MCP_RETRY).await;
                            send(&mut input, &super::codec::control(&expected, "mcp_status"))
                                .await?;
                        }
                    }
                }
                Err::<(), _>(
                    super::unsupported("Claude closed before app MCP startup settled.").into(),
                )
            },
            |_| None,
        ),
    );
    let upstream = async {
        let provider_pid = *pid
            .wait_for(|pid| *pid != 0)
            .await
            .map_err(|_| malformed())?;
        let shim = endpoint
            .accept(listener, provider_pid, policy, &child_stop, deadline)
            .await?;
        super::upstream::ACTIVE
            .scope(
                admission,
                process::with_session_child(
                    upstream_spec,
                    &child_stop,
                    deadline,
                    |input, output| {
                        startup(
                            shim,
                            super::PolicyInput::new(input, policy.clone()),
                            output,
                            config,
                            Some(policy),
                            async {
                                status
                                    .wait_for(|connected| *connected)
                                    .await
                                    .map_err(|_| malformed())?;
                                Ok(())
                            },
                        )
                    },
                    |_| None,
                ),
            )
            .await?;
        Err(super::unsupported("The app MCP handoff is established. Prompt release still requires qualified startup and turn attribution.").into())
    };
    tokio::pin!(provider, upstream);
    tokio::select! {
        biased;
        () = policy.wait_revoked() => {
            policy.await_fence_delivery().await;
            halt.request(StopReason::Cancel);
            let _ = tokio::join!(&mut provider, &mut upstream);
            Err(super::revoked().into())
        }
        () = stop.wait() => {
            halt.request(StopReason::Cancel);
            let _ = tokio::join!(&mut provider, &mut upstream);
            Err(Failure::cancelled().into())
        }
        () = tokio::time::sleep_until(deadline) => {
            halt.request(StopReason::Cancel);
            let _ = tokio::join!(&mut provider, &mut upstream);
            Err(Failure::timeout().into())
        }
        result = &mut upstream => {
            halt.request(StopReason::Cancel);
            let _ = provider.await;
            result
        }
        result = &mut provider => {
            halt.request(StopReason::Cancel);
            let _ = upstream.await;
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};

    async fn read(input: &mut BufReader<DuplexStream>) -> Value {
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn raw_inventory_mismatch_and_uncorrelated_replies_never_reach_the_shim() {
        for failure in [
            "none",
            "extra_tool",
            "wrong_id",
            "invalid_notification_id",
            "invalid_initialize",
        ] {
            let (core_shim, fake_shim) = tokio::io::duplex(8192);
            let (core_upstream, fake_upstream) = tokio::io::duplex(8192);
            let config = Config {
                command: "/fixture".into(),
                args: vec![],
                allowed_tools: vec!["ping".into()],
                native_tools: vec![],
            };
            let (upstream_out, upstream_in) = tokio::io::split(core_upstream);
            let fixture = async {
                let mut shim = BufReader::new(fake_shim);
                let mut upstream = BufReader::new(fake_upstream);
                for (id, method) in [
                    (0, "initialize"),
                    (1, "notifications/initialized"),
                    (2, "tools/list"),
                ] {
                    let mut request = json!({"jsonrpc":"2.0","method":method});
                    if id == 0 {
                        request["params"] = json!({"protocolVersion":"fixture","capabilities":{},
                            "clientInfo":{"name":"fake-cli","version":"fixture"}});
                    }
                    if id != 1 {
                        request["id"] = json!(id);
                    }
                    if id == 1 && failure == "invalid_notification_id" {
                        request["id"] = Value::Null;
                    }
                    send(shim.get_mut(), &json!({"type":"mcp","frame":request}))
                        .await
                        .unwrap();
                    if id == 1 && failure == "invalid_notification_id" {
                        let mut line = String::new();
                        assert_eq!(upstream.read_line(&mut line).await.unwrap(), 0);
                        break;
                    }
                    assert_eq!(read(&mut upstream).await, request);
                    if id == 1 {
                        continue;
                    }
                    let mut tools = vec![json!({"name":"ping"})];
                    if failure == "extra_tool" {
                        tools.push(json!({"name":"other"}));
                    }
                    let reply_id = if id == 2 && failure == "wrong_id" {
                        3
                    } else {
                        id
                    };
                    let result = if id == 0 && failure == "invalid_initialize" {
                        json!({"protocolVersion":"fixture"})
                    } else if id == 2 {
                        json!({"tools":tools})
                    } else {
                        json!({"protocolVersion":"fixture","serverInfo":{"name":"fixture","version":"1"},"capabilities":{"tools":{}}})
                    };
                    send(
                        upstream.get_mut(),
                        &json!({"jsonrpc":"2.0","id":reply_id,"result":result}),
                    )
                    .await
                    .unwrap();
                    if (id == 2 && failure != "none")
                        || (id == 0 && failure == "invalid_initialize")
                    {
                        let mut line = String::new();
                        assert_eq!(shim.read_line(&mut line).await.unwrap(), 0);
                        break;
                    } else {
                        assert_eq!(read(&mut shim).await["frame"]["id"], id);
                    }
                }
            };
            let (result, ()) = tokio::join!(
                startup(core_shim, upstream_in, upstream_out, &config, None, async {
                    Ok(())
                }),
                fixture
            );
            assert_eq!(result.is_ok(), failure == "none", "{failure}");
        }
    }
}
