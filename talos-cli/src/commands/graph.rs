use std::collections::BTreeSet;
use std::fmt::Write;

use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::NodeInfo;
use talos_common::session::ProtocolClient;

pub async fn dot<C: ProtocolClient>(client: &mut C) -> Result<(), Box<dyn std::error::Error>> {
    match client.request(Request::ListNodes).await? {
        Response::NodeList(nodes) => {
            print!("{}", to_dot(&nodes));
            Ok(())
        }
        Response::Error(e) => Err(e.into()),
        _ => Err("unexpected response".into()),
    }
}

/// Render nodes as boxes and topics as ellipses, with publisher -> topic and
/// topic -> subscriber edges. IDs carry an `n:`/`t:` prefix so a node and a
/// topic with the same name stay separate vertices.
fn to_dot(nodes: &[NodeInfo]) -> String {
    let mut out = String::from("digraph ros {\n  rankdir=LR;\n");
    let mut topics = BTreeSet::new();
    let mut edges = Vec::new();

    for node in nodes {
        let fqn = node_fqn(node);
        let id = quote(&format!("n:{fqn}"));
        let _ = writeln!(out, "  {id} [shape=box, label={}];", quote(&fqn));
        for topic in &node.publishers {
            topics.insert(topic.as_str());
            edges.push(format!("{id} -> {}", quote(&format!("t:{topic}"))));
        }
        for topic in &node.subscribers {
            topics.insert(topic.as_str());
            edges.push(format!("{} -> {id}", quote(&format!("t:{topic}"))));
        }
    }
    for topic in topics {
        let id = quote(&format!("t:{topic}"));
        let _ = writeln!(out, "  {id} [shape=ellipse, label={}];", quote(topic));
    }
    for edge in edges {
        let _ = writeln!(out, "  {edge};");
    }
    out.push_str("}\n");
    out
}

// Same rule as the TUI's `node_fqn`.
fn node_fqn(node: &NodeInfo) -> String {
    if node.namespace.is_empty() || node.namespace == "/" {
        format!("/{}", node.name)
    } else {
        format!("{}/{}", node.namespace.trim_end_matches('/'), node.name)
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, namespace: &str, publishers: &[&str], subscribers: &[&str]) -> NodeInfo {
        NodeInfo {
            name: name.into(),
            namespace: namespace.into(),
            publishers: publishers.iter().map(|s| s.to_string()).collect(),
            subscribers: subscribers.iter().map(|s| s.to_string()).collect(),
            services: vec!["/ignored/service".into()],
        }
    }

    #[test]
    fn renders_small_graph() {
        let nodes = vec![
            node("talker", "/", &["/chatter"], &[]),
            node("listener", "/demo/", &["/rosout"], &["/chatter"]),
            node("odd\"name\\", "", &[], &["/we\"ird"]),
        ];

        let expected = r#"digraph ros {
  rankdir=LR;
  "n:/talker" [shape=box, label="/talker"];
  "n:/demo/listener" [shape=box, label="/demo/listener"];
  "n:/odd\"name\\" [shape=box, label="/odd\"name\\"];
  "t:/chatter" [shape=ellipse, label="/chatter"];
  "t:/rosout" [shape=ellipse, label="/rosout"];
  "t:/we\"ird" [shape=ellipse, label="/we\"ird"];
  "n:/talker" -> "t:/chatter";
  "n:/demo/listener" -> "t:/rosout";
  "t:/chatter" -> "n:/demo/listener";
  "t:/we\"ird" -> "n:/odd\"name\\";
}
"#;
        assert_eq!(to_dot(&nodes), expected);
    }

    #[test]
    fn empty_graph_is_valid_dot() {
        assert_eq!(to_dot(&[]), "digraph ros {\n  rankdir=LR;\n}\n");
    }
}
