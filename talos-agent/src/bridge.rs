use ros_env::sensor_msgs;
use std::sync::Arc;

use rclrs::{CreateBasicExecutor, IntoPrimitiveOptions};
use talos_common::config::{AgentConfig, QosProfile};
use talos_common::protocol::messages::Response;
use tokio::sync::mpsc;
use tracing::info;

use crate::conversions::message_type_entry;
use crate::diagnostics::{self, DiagnosticsPublisher};
use crate::{GraphHandle, JointPublisher};

fn subscription_options<'a>(topic: &'a str, qos: &QosProfile) -> rclrs::PrimitiveOptions<'a> {
    match qos {
        QosProfile::Default => topic.into_primitive_options(),
        QosProfile::SensorData => topic.sensor_data_qos(),
        QosProfile::TransientLocal => topic.reliable().transient_local(),
    }
}

/// Sender half for ROS 2 callbacks to forward topic data to the router task
/// without blocking on the router lock.
pub type BridgeSender = mpsc::UnboundedSender<Response>;

pub async fn run(
    config: Arc<AgentConfig>,
    bridge_tx: BridgeSender,
    joint_publisher: JointPublisher,
    graph_handle: GraphHandle,
    diagnostics_publisher: DiagnosticsPublisher,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let context = rclrs::Context::default_from_env()?;
    let mut executor = context.create_basic_executor();
    let node = executor.create_node("talos_agent")?;

    // Held until the executor stops spinning: dropping a subscription handle
    // removes it from the wait set and silently stops message delivery.
    let mut subscriptions = Vec::new();

    for sub_config in &config.subscriptions {
        let topic = sub_config.topic.clone();
        let type_name = sub_config.msg_type.clone();
        let opts = subscription_options(&topic, &sub_config.qos);
        let tx = bridge_tx.clone();

        if let Some(entry) = message_type_entry(&type_name) {
            subscriptions.push(entry.subscribe(
                &node,
                opts,
                topic.clone(),
                type_name.clone(),
                tx,
            )?);
            info!(topic = %topic, msg_type = %type_name, "subscribed");
        } else {
            // No compiled-in converter: fall back to a runtime dynamic-message
            // subscription that resolves the type via introspection typesupport.
            crate::dynamic::log_dynamic_fallback(&topic, &type_name);
            subscriptions.push(crate::dynamic::subscribe_dynamic(
                &node,
                opts,
                topic.clone(),
                type_name.clone(),
                tx,
            )?);
            info!(topic = %topic, msg_type = %type_name, "subscribed (dynamic)");
        }
    }

    if let Some(control) = &config.control {
        let publisher = node.create_publisher::<sensor_msgs::msg::JointState>(&control.topic)?;
        info!(topic = %control.topic, "joint command publisher created");
        *joint_publisher.lock().await = Some(publisher);
    }

    if config.diagnostics.is_some() {
        let publisher = node.create_publisher::<ros_env::diagnostic_msgs::msg::DiagnosticArray>(
            diagnostics::TOPIC,
        )?;
        info!(topic = diagnostics::TOPIC, "diagnostics publisher created");
        *diagnostics_publisher.lock().await = Some(publisher);
    }

    *graph_handle.lock().await = Some(Arc::clone(&node));

    info!("rclrs node spinning");
    // `spin` blocks and runs every ROS 2 callback on its thread, so it gets one
    // of its own: on a tokio worker it would starve the bridge→router forwarder.
    // Dropping `_stop` ends the spin. That happens when this future is dropped,
    // which runtime shutdown does before it waits for blocking threads.
    let (_stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let until_stopped = executor.commands().run(async move {
        let _ = stopped.await;
    });
    tokio::task::spawn_blocking(move || {
        executor.spin(rclrs::SpinOptions::new().until_promise_resolved(until_stopped))
    })
    .await?;

    drop(subscriptions);
    *graph_handle.lock().await = None;

    Ok(())
}
