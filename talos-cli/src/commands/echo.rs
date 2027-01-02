use talos_common::protocol::types::DynValue;
use talos_common::session::ProtocolClient;

pub async fn run<C: ProtocolClient>(
    client: &mut C,
    topic: String,
    count: usize,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match client.subscribe(std::slice::from_ref(&topic)).await {
        Ok(subs) if subs.is_empty() => {
            return Err(format!(
                "agent did not confirm subscription to '{topic}' (is it in the agent's [[subscriptions]]?)"
            )
            .into());
        }
        Err(e) => {
            return Err(format!("failed to subscribe to '{topic}': {e}").into());
        }
        _ => {}
    }

    let mut received = 0usize;
    loop {
        let (recv_topic, frame) = client.recv_data().await?;
        if recv_topic == topic {
            if json {
                let line = serde_json::json!({
                    "topic": recv_topic,
                    "stamp": frame.stamp,
                    "data": crate::json::dynvalue(&frame.data),
                });
                println!("{line}");
            } else {
                print_dynvalue(&frame.data, 0);
                println!("---");
            }
            received += 1;
            if count > 0 && received >= count {
                break;
            }
        }
    }

    Ok(())
}

pub(crate) fn print_dynvalue(value: &DynValue, indent: usize) {
    let pad = "  ".repeat(indent);
    match value {
        DynValue::Bool(v) => println!("{pad}{v}"),
        DynValue::I8(v) => println!("{pad}{v}"),
        DynValue::U8(v) => println!("{pad}{v}"),
        DynValue::I16(v) => println!("{pad}{v}"),
        DynValue::U16(v) => println!("{pad}{v}"),
        DynValue::I32(v) => println!("{pad}{v}"),
        DynValue::U32(v) => println!("{pad}{v}"),
        DynValue::I64(v) => println!("{pad}{v}"),
        DynValue::U64(v) => println!("{pad}{v}"),
        DynValue::F32(v) => println!("{pad}{v}"),
        DynValue::F64(v) => println!("{pad}{v}"),
        DynValue::String(v) => println!("{pad}\"{v}\""),
        DynValue::Bytes(v) => println!("{pad}[{} bytes]", v.len()),
        DynValue::Array(arr) => {
            println!("{pad}[");
            for item in arr {
                print_dynvalue(item, indent + 1);
            }
            println!("{pad}]");
        }
        DynValue::Struct { type_name, fields } => {
            println!("{pad}{type_name} {{");
            for (name, val) in fields {
                print!("{pad}  {name}: ");
                match val {
                    DynValue::Struct { .. } | DynValue::Array(_) => {
                        println!();
                        print_dynvalue(val, indent + 2);
                    }
                    _ => print_dynvalue(val, 0),
                }
            }
            println!("{pad}}}");
        }
    }
}
