use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use ros_env::rcl_interfaces;

use talos_common::protocol::messages::Response;
use talos_common::protocol::types::{ParamInfo, ParamValue};
use tracing::{info, warn};

use crate::GraphHandle;
use crate::conversions::{param_descriptor_from_ros, param_value_from_ros, param_value_to_ros};

const PARAM_SERVICE_WAIT: Duration = Duration::from_secs(5);
const PARAM_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// List all parameters declared by `node` and fetch their current values.
pub(super) async fn list_parameters(node: &str, graph_handle: &GraphHandle) -> Response {
    let ros_node = match graph_handle.lock().await.clone() {
        Some(n) => n,
        None => return Response::Error("ROS 2 node not available yet".into()),
    };
    let base = match normalize_node_name(node) {
        Some(b) => b,
        None => return Response::Error("node name must not be empty".into()),
    };

    let list_service = format!("{base}/list_parameters");
    let list_client =
        match service_client::<rcl_interfaces::srv::ListParameters>(&ros_node, &list_service) {
            Ok(c) => c,
            Err(e) => return Response::Error(format!("failed to create parameter client: {e}")),
        };
    if !wait_for_service(&list_client).await {
        return Response::Error(format!("parameter services for '{base}' are not available"));
    }

    let list_req = rcl_interfaces::srv::ListParameters_Request::default();
    let names = match call_service(&list_client, list_req).await {
        Ok(resp) => resp.result.names,
        Err(e) => return Response::Error(e),
    };

    match fetch_parameter_values(&ros_node, &base, names).await {
        Ok(parameters) => Response::Parameters {
            node: base,
            parameters,
        },
        Err(e) => Response::Error(e),
    }
}

/// Fetch the current values of named parameters of `node`.
pub(super) async fn get_parameters(
    node: &str,
    names: &[String],
    graph_handle: &GraphHandle,
) -> Response {
    let ros_node = match graph_handle.lock().await.clone() {
        Some(n) => n,
        None => return Response::Error("ROS 2 node not available yet".into()),
    };
    let base = match normalize_node_name(node) {
        Some(b) => b,
        None => return Response::Error("node name must not be empty".into()),
    };

    match fetch_parameter_values(&ros_node, &base, names.to_vec()).await {
        Ok(parameters) => Response::Parameters {
            node: base,
            parameters,
        },
        Err(e) => Response::Error(e),
    }
}

/// Set a single parameter on `node` and report the per-parameter result.
pub(super) async fn set_parameter(
    node: &str,
    name: &str,
    value: &ParamValue,
    graph_handle: &GraphHandle,
) -> Response {
    let ros_node = match graph_handle.lock().await.clone() {
        Some(n) => n,
        None => return Response::Error("ROS 2 node not available yet".into()),
    };
    let base = match normalize_node_name(node) {
        Some(b) => b,
        None => return Response::Error("node name must not be empty".into()),
    };

    let set_service = format!("{base}/set_parameters");
    let set_client =
        match service_client::<rcl_interfaces::srv::SetParameters>(&ros_node, &set_service) {
            Ok(c) => c,
            Err(e) => return Response::Error(format!("failed to create parameter client: {e}")),
        };
    if !wait_for_service(&set_client).await {
        return Response::Error(format!("parameter services for '{base}' are not available"));
    }

    let param = rcl_interfaces::msg::Parameter {
        name: name.to_string(),
        value: param_value_to_ros(value),
    };
    let set_req = rcl_interfaces::srv::SetParameters_Request {
        parameters: vec![param],
    };

    let resp = match call_service(&set_client, set_req).await {
        Ok(r) => r,
        Err(e) => return Response::Error(e),
    };
    match resp.results.into_iter().next() {
        Some(result) => {
            if result.successful {
                info!(node = %base, name = %name, "parameter set");
            } else {
                warn!(node = %base, name = %name, reason = %result.reason, "parameter set rejected");
            }
            Response::ParameterSet {
                node: base,
                name: name.to_string(),
                successful: result.successful,
                reason: result.reason,
            }
        }
        None => Response::Error("set_parameters returned no result".into()),
    }
}

/// Call `<node>/get_parameters` and `<node>/describe_parameters` for `names`
/// and pair each name with its value and descriptor.
async fn fetch_parameter_values(
    ros_node: &rclrs::Node,
    base: &str,
    names: Vec<String>,
) -> Result<Vec<ParamInfo>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }

    let get_service = format!("{base}/get_parameters");
    let get_client = service_client::<rcl_interfaces::srv::GetParameters>(ros_node, &get_service)
        .map_err(|e| format!("failed to create parameter client: {e}"))?;
    if !wait_for_service(&get_client).await {
        return Err(format!("parameter services for '{base}' are not available"));
    }

    let get_req = rcl_interfaces::srv::GetParameters_Request {
        names: names.clone(),
    };
    let resp = call_service(&get_client, get_req).await?;

    // Descriptors only inform the user; values are still worth showing without them.
    let descriptors = describe_parameters(ros_node, base, names.clone())
        .await
        .unwrap_or_else(|e| {
            warn!(node = %base, "describe_parameters failed: {e}");
            Vec::new()
        });

    Ok(names
        .into_iter()
        .zip(resp.values.iter())
        .enumerate()
        .map(|(i, (name, value))| ParamInfo {
            name,
            value: param_value_from_ros(value),
            descriptor: descriptors
                .get(i)
                .map(param_descriptor_from_ros)
                .unwrap_or_default(),
        })
        .collect())
}

async fn describe_parameters(
    ros_node: &rclrs::Node,
    base: &str,
    names: Vec<String>,
) -> Result<Vec<rcl_interfaces::msg::ParameterDescriptor>, String> {
    let service = format!("{base}/describe_parameters");
    let client = service_client::<rcl_interfaces::srv::DescribeParameters>(ros_node, &service)
        .map_err(|e| format!("failed to create parameter client: {e}"))?;
    if !wait_for_service(&client).await {
        return Err(format!("'{service}' is not available"));
    }
    let req = rcl_interfaces::srv::DescribeParameters_Request { names };
    Ok(call_service(&client, req).await?.descriptors)
}

/// Normalise a node name to a fully-qualified, absolute name (leading `/`,
/// no trailing `/`). Returns `None` for an empty or root-only name.
pub(super) fn normalize_node_name(node: &str) -> Option<String> {
    let trimmed = node.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        Some(trimmed.to_string())
    } else {
        Some(format!("/{trimmed}"))
    }
}

/// Service clients by service name, for the agent's current ROS node.
struct ClientCache {
    node: Weak<rclrs::NodeState>,
    clients: HashMap<String, Arc<dyn Any + Send + Sync>>,
}

// shortcut: never evicts clients of nodes that left the graph; add an LRU if
// agents talk to many short-lived nodes.
static CLIENTS: LazyLock<Mutex<ClientCache>> = LazyLock::new(|| {
    Mutex::new(ClientCache {
        node: Weak::new(),
        clients: HashMap::new(),
    })
});

/// The client for `service`, reused across requests. A new client's first
/// request can be lost while the server is still discovering it, and every
/// new client restarts that discovery.
pub(super) fn service_client<T: rosidl_runtime_rs::Service>(
    node: &rclrs::Node,
    service: &str,
) -> Result<rclrs::Client<T>, rclrs::RclrsError> {
    let mut cache = CLIENTS.lock().unwrap_or_else(|e| e.into_inner());
    if !Weak::ptr_eq(&cache.node, &Arc::downgrade(node)) {
        cache.node = Arc::downgrade(node);
        cache.clients.clear();
    }
    if let Some(client) = cache
        .clients
        .get(service)
        .and_then(|c| Arc::clone(c).downcast::<rclrs::ClientState<T>>().ok())
    {
        return Ok(client);
    }
    let client = node.create_client::<T>(service)?;
    cache.clients.insert(service.to_string(), client.clone());
    Ok(client)
}

/// Wait until a service server is available for `client`, bounded by
/// [`PARAM_SERVICE_WAIT`].
pub(super) async fn wait_for_service<T: rosidl_runtime_rs::Service>(
    client: &rclrs::Client<T>,
) -> bool {
    if client.service_is_ready().unwrap_or(false) {
        return true;
    }
    let ready = client.notify_on_service_ready();
    matches!(
        tokio::time::timeout(PARAM_SERVICE_WAIT, ready).await,
        Ok(Ok(()))
    )
}

/// Send a request on `client` and await its response, bounded by
/// [`PARAM_CALL_TIMEOUT`].
pub(super) async fn call_service<T: rosidl_runtime_rs::Service>(
    client: &rclrs::Client<T>,
    request: T::Request,
) -> Result<T::Response, String> {
    let promise: rclrs::Promise<T::Response> = client
        .call(request)
        .map_err(|e| format!("service call failed: {e}"))?;
    match tokio::time::timeout(PARAM_CALL_TIMEOUT, promise).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(_)) => Err("service response was dropped".into()),
        Err(_) => Err("service call timed out".into()),
    }
}

#[cfg(test)]
mod tests {
    use rclrs::CreateBasicExecutor;

    use super::*;

    #[test]
    fn service_clients_are_reused_per_node() {
        type Get = rcl_interfaces::srv::GetParameters;
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let executor = context.create_basic_executor();
        let node = executor.create_node("talos_client_cache_test").unwrap();

        let a = service_client::<Get>(&node, "/n/get_parameters").unwrap();
        let b = service_client::<Get>(&node, "/n/get_parameters").unwrap();
        assert!(Arc::ptr_eq(&a, &b));

        let other = executor.create_node("talos_client_cache_test_2").unwrap();
        let c = service_client::<Get>(&other, "/n/get_parameters").unwrap();
        assert!(!Arc::ptr_eq(&a, &c), "a new node gets new clients");
    }
}
