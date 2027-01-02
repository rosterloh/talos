//! Calling allow-listed ROS 2 services on behalf of a client.
//!
//! Only services listed in the agent config's `[services]` table are callable,
//! and each is bound to a compiled-in message type. rclrs has no dynamic service
//! client, so the type must be compiled in: the agent parses the request JSON
//! into that type, calls the service under a timeout, and renders the response
//! as a `DynValue` so clients need no message definitions.

use std::time::Duration;

use ros_env::{example_interfaces, std_srvs};
use talos_common::config::AgentConfig;
use talos_common::protocol::messages::Response;
use talos_common::protocol::types::DynValue;
use tracing::warn;

use super::control::ControlHandle;
use super::parameters::{service_client, wait_for_service};
use crate::GraphHandle;

/// How long to wait for a service response. On expiry the outcome is reported
/// as unknown, because the service may still have run.
const SERVICE_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Call the allow-listed service `service`, parsing `request` (JSON) into the
/// service's compiled-in request type.
pub(super) async fn call_service(
    service: &str,
    request: &str,
    config: &AgentConfig,
    graph_handle: &GraphHandle,
    control: &ControlHandle,
) -> Response {
    let Some(cfg) = config.services.get(service) else {
        warn!(service = %service, "service call refused: not in the allow-list");
        return Response::Error(format!(
            "service '{service}' is not in the agent's allow-list"
        ));
    };

    let stop_gate = (!cfg.allowed_while_stopped).then_some(control);
    if let Some(control) = stop_gate
        && control.lock().await.stop_latched()
    {
        return stop_refusal(service);
    }

    call_typed(service, &cfg.msg_type, request, graph_handle, stop_gate).await
}

fn stop_refusal(service: &str) -> Response {
    warn!(service = %service, "service call refused: software stop is latched");
    Response::Error(
        "refused: the software stop is latched; clear it, or mark this service \
         allowed_while_stopped"
            .into(),
    )
}

/// Parse the request into the compiled-in type named by `msg_type`, then call
/// the service. The type must be one the agent was built with.
async fn call_typed(
    service: &str,
    msg_type: &str,
    request: &str,
    graph_handle: &GraphHandle,
    stop_gate: Option<&ControlHandle>,
) -> Response {
    match msg_type {
        "example_interfaces/srv/AddTwoInts" => match parse_add_two_ints(request) {
            Ok(req) => {
                call_one::<example_interfaces::srv::AddTwoInts>(
                    service,
                    req,
                    graph_handle,
                    stop_gate,
                    add_two_ints_response_to_dynvalue,
                )
                .await
            }
            Err(e) => Response::Error(e),
        },
        "std_srvs/srv/SetBool" => match parse_set_bool(request) {
            Ok(req) => {
                call_one::<std_srvs::srv::SetBool>(
                    service,
                    req,
                    graph_handle,
                    stop_gate,
                    set_bool_response_to_dynvalue,
                )
                .await
            }
            Err(e) => Response::Error(e),
        },
        "std_srvs/srv/Trigger" => match parse_trigger(request) {
            Ok(req) => {
                call_one::<std_srvs::srv::Trigger>(
                    service,
                    req,
                    graph_handle,
                    stop_gate,
                    trigger_response_to_dynvalue,
                )
                .await
            }
            Err(e) => Response::Error(e),
        },
        "std_srvs/srv/Empty" => match parse_empty(request) {
            Ok(req) => {
                call_one::<std_srvs::srv::Empty>(
                    service,
                    req,
                    graph_handle,
                    stop_gate,
                    empty_response_to_dynvalue,
                )
                .await
            }
            Err(e) => Response::Error(e),
        },
        other => Response::Error(format!("service type '{other}' is not compiled in")),
    }
}

/// Create (or reuse) the client for `service`, wait for a server, send
/// `request` and await the response under [`SERVICE_CALL_TIMEOUT`]. With a
/// `stop_gate`, nothing is sent once its software stop is latched.
async fn call_one<T>(
    service: &str,
    request: T::Request,
    graph_handle: &GraphHandle,
    stop_gate: Option<&ControlHandle>,
    convert: impl FnOnce(&T::Response) -> DynValue,
) -> Response
where
    T: rosidl_runtime_rs::Service,
{
    let Some(ros_node) = graph_handle.lock().await.clone() else {
        return Response::Error("ROS 2 node not available yet".into());
    };
    let client = match service_client::<T>(&ros_node, service) {
        Ok(c) => c,
        Err(e) => {
            return Response::Error(format!(
                "failed to create service client for '{service}': {e}"
            ));
        }
    };
    if !wait_for_service(&client).await {
        return Response::Error(format!("service '{service}' is not available"));
    }
    let sent = {
        // Held across the send so a stop during the wait above can't be overtaken,
        // but not across the response: a slow service must not delay a stop.
        let lease = match stop_gate {
            Some(control) => Some(control.lock().await),
            None => None,
        };
        if lease.as_ref().is_some_and(|l| l.stop_latched()) {
            return stop_refusal(service);
        }
        client.call(request)
    };
    let promise = match sent {
        Ok(p) => p,
        Err(e) => return Response::Error(format!("service call failed: {e}")),
    };
    match tokio::time::timeout(SERVICE_CALL_TIMEOUT, promise).await {
        Ok(Ok(resp)) => Response::ServiceResult {
            result: convert(&resp),
        },
        Ok(Err(_)) => Response::Error(format!("service '{service}' response was dropped")),
        Err(_) => Response::Error(format!(
            "service '{service}' timed out after {SERVICE_CALL_TIMEOUT:?}; the result is \
             unknown — the service may still have run"
        )),
    }
}

fn parse_object(json: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid JSON: {e}"))?;
    if !value.is_object() {
        return Err("request must be a JSON object".into());
    }
    Ok(value)
}

fn parse_add_two_ints(json: &str) -> Result<example_interfaces::srv::AddTwoInts_Request, String> {
    let obj = parse_object(json)?;
    let a = obj
        .get("a")
        .and_then(serde_json::Value::as_i64)
        .ok_or("field 'a' must be an integer")?;
    let b = obj
        .get("b")
        .and_then(serde_json::Value::as_i64)
        .ok_or("field 'b' must be an integer")?;
    Ok(example_interfaces::srv::AddTwoInts_Request { a, b })
}

fn parse_set_bool(json: &str) -> Result<std_srvs::srv::SetBool_Request, String> {
    let obj = parse_object(json)?;
    let data = obj
        .get("data")
        .and_then(serde_json::Value::as_bool)
        .ok_or("field 'data' must be a boolean")?;
    Ok(std_srvs::srv::SetBool_Request { data })
}

fn parse_trigger(json: &str) -> Result<std_srvs::srv::Trigger_Request, String> {
    // The request carries no fields; validate the JSON, then use the default.
    parse_object(json)?;
    Ok(std_srvs::srv::Trigger_Request {
        structure_needs_at_least_one_member: 0,
    })
}

fn parse_empty(json: &str) -> Result<std_srvs::srv::Empty_Request, String> {
    parse_object(json)?;
    Ok(std_srvs::srv::Empty_Request {
        structure_needs_at_least_one_member: 0,
    })
}

fn add_two_ints_response_to_dynvalue(
    resp: &example_interfaces::srv::AddTwoInts_Response,
) -> DynValue {
    DynValue::Struct {
        type_name: "example_interfaces/srv/AddTwoInts_Response".into(),
        fields: vec![("sum".into(), DynValue::I64(resp.sum))],
    }
}

fn set_bool_response_to_dynvalue(resp: &std_srvs::srv::SetBool_Response) -> DynValue {
    DynValue::Struct {
        type_name: "std_srvs/srv/SetBool_Response".into(),
        fields: vec![
            ("success".into(), DynValue::Bool(resp.success)),
            ("message".into(), DynValue::String(resp.message.clone())),
        ],
    }
}

fn trigger_response_to_dynvalue(resp: &std_srvs::srv::Trigger_Response) -> DynValue {
    DynValue::Struct {
        type_name: "std_srvs/srv/Trigger_Response".into(),
        fields: vec![
            ("success".into(), DynValue::Bool(resp.success)),
            ("message".into(), DynValue::String(resp.message.clone())),
        ],
    }
}

fn empty_response_to_dynvalue(_resp: &std_srvs::srv::Empty_Response) -> DynValue {
    DynValue::Struct {
        type_name: "std_srvs/srv/Empty_Response".into(),
        fields: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_two_ints_request_parses_fields() {
        let req = parse_add_two_ints(r#"{"a": 20, "b": 22}"#).unwrap();
        assert_eq!(req.a, 20);
        assert_eq!(req.b, 22);
    }

    #[test]
    fn add_two_ints_request_rejects_missing_field() {
        assert!(parse_add_two_ints(r#"{"a": 20}"#).is_err());
        assert!(parse_add_two_ints("not json").is_err());
        assert!(parse_add_two_ints("[]").is_err());
    }

    #[test]
    fn set_bool_request_parses_and_rejects() {
        assert!(parse_set_bool(r#"{"data": true}"#).unwrap().data);
        assert!(parse_set_bool(r#"{"data": "yes"}"#).is_err());
        assert!(parse_set_bool("{}").is_err());
    }

    #[test]
    fn empty_and_trigger_requests_accept_any_object() {
        assert!(parse_empty("{}").is_ok());
        assert!(parse_trigger("{}").is_ok());
        assert!(parse_empty("nope").is_err());
    }

    #[test]
    fn responses_render_as_dynvalue_structs() {
        let sum =
            add_two_ints_response_to_dynvalue(&example_interfaces::srv::AddTwoInts_Response {
                sum: 42,
            });
        assert_eq!(sum.get("sum").and_then(DynValue::as_i64), Some(42));

        let set = set_bool_response_to_dynvalue(&std_srvs::srv::SetBool_Response {
            success: true,
            message: "ok".into(),
        });
        assert_eq!(set.get("success").and_then(DynValue::as_bool), Some(true));
        assert_eq!(set.get("message").and_then(DynValue::as_str), Some("ok"));

        assert!(
            empty_response_to_dynvalue(&std_srvs::srv::Empty_Response {
                structure_needs_at_least_one_member: 0
            })
            .as_array()
            .is_none()
        );
    }
}
