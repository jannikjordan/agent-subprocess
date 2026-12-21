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

async fn send(output: &mut (impl AsyncWrite + Unpin), frame: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(frame).map_err(|_| malformed())?;
    bytes.push(b'\n');
    if bytes.len() > MAX_RECORD {
        return Err(malformed().into());
    }
    output.write_all(&bytes).await?;
    Ok(())
}

pub(super) async fn startup(
    shim: impl AsyncRead + AsyncWrite + Unpin,
    mut upstream_in: impl AsyncWrite + Unpin,
    upstream_out: impl AsyncRead + Unpin,
    config: &Config,
) -> Result<()> {
    let (shim_in, mut shim_out) = tokio::io::split(shim);
    let mut shim = Reader::<_, Value>::with_limit(BufReader::new(shim_in), MAX_RECORD);
    let mut upstream = Reader::<_, Value>::with_limit(BufReader::new(upstream_out), MAX_RECORD);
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
        let id = frame.get("id").filter(|id| id.is_string() || id.is_i64());
        if (method == "notifications/initialized") != id.is_none() {
            return Err(malformed().into());
        }
        send(&mut upstream_in, frame).await?;
        let Some(id) = id else { continue };
        let response = upstream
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
        if method == "tools/list" {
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
        send(&mut shim_out, &json!({"type":"mcp_reply","frame":response})).await?;
    }
    Ok(())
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
    let (publish_pid, mut pid) = watch::channel(0);
    let (admission, upstream_spec) =
        super::upstream::LaunchAdmission::prepare(config, &provider_spec.cwd)?;
    let provider = super::shim::CLI_PID.scope(
        publish_pid,
        process::with_session_child(
            provider_spec,
            &child_stop,
            deadline,
            |input, output| async move {
                let mut input = super::PolicyInput {
                    inner: input,
                    policy: policy.clone(),
                };
                let mut output = Reader::<_, Value>::new(BufReader::new(output));
                send(
                    &mut input,
                    &super::codec::control("app-shim-init", "initialize"),
                )
                .await?;
                while let Some(frame) = output.next().await.map_err(|_| malformed())? {
                    if frame["type"] == "control_response"
                        && frame["response"]["request_id"] == "app-shim-init"
                    {
                        super::check_mode(&frame["response"]["response"])?;
                        if frame["response"]["subtype"] != "success"
                            || frame["response"]["response"]["current_permission_mode"] != "dontAsk"
                        {
                            return Err(mismatch(
                                "Claude did not report the expected app shim permission mode.",
                            )
                            .into());
                        }
                        send(
                            &mut input,
                            &super::codec::control("app-shim-status", "mcp_status"),
                        )
                        .await?;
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
            .accept(provider_pid, policy, &child_stop, deadline)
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
                            super::PolicyInput {
                                inner: input,
                                policy: policy.clone(),
                            },
                            output,
                            config,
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
        for failure in ["none", "extra_tool", "wrong_id"] {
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
                    if id != 1 {
                        request["id"] = json!(id);
                    }
                    send(shim.get_mut(), &json!({"type":"mcp","frame":request}))
                        .await
                        .unwrap();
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
                    let result = if id == 2 {
                        json!({"tools":tools})
                    } else {
                        json!({"protocolVersion":"fixture"})
                    };
                    send(
                        upstream.get_mut(),
                        &json!({"jsonrpc":"2.0","id":reply_id,"result":result}),
                    )
                    .await
                    .unwrap();
                    if id == 2 && failure != "none" {
                        let mut line = String::new();
                        assert_eq!(shim.read_line(&mut line).await.unwrap(), 0);
                    } else {
                        assert_eq!(read(&mut shim).await["frame"]["id"], id);
                    }
                }
            };
            let (result, ()) = tokio::join!(
                startup(core_shim, upstream_in, upstream_out, &config),
                fixture
            );
            assert_eq!(result.is_ok(), failure == "none", "{failure}");
        }
    }
}
