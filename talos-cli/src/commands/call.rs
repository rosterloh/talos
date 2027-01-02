use talos_common::protocol::messages::{Request, Response};
use talos_common::session::ProtocolClient;

/// Call an allow-listed service, sending `request` (a JSON body) and printing
/// the response. The agent enforces the allow-list, the control role and the
/// software stop, parses `request` into the service's compiled-in type and puts
/// a timeout on the call, so a timeout reply states that the result is unknown.
pub async fn call<C: ProtocolClient>(
    client: &mut C,
    service: String,
    request: String,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let response = client
        .request(Request::CallService { service, request })
        .await?;
    match response {
        Response::ServiceResult { result } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&crate::json::dynvalue(&result))?
                );
            } else {
                super::echo::print_dynvalue(&result, 0);
            }
            Ok(())
        }
        Response::Error(e) => Err(e.into()),
        _ => Err("unexpected response".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use talos_common::error::Error;
    use talos_common::protocol::types::{DynValue, TopicFrame, TopicSub};

    struct FakeClient {
        request: Option<Request>,
        response: Option<Response>,
    }

    impl ProtocolClient for FakeClient {
        async fn request(&mut self, req: Request) -> Result<Response, Error> {
            self.request = Some(req);
            self.response
                .take()
                .ok_or_else(|| Error::Config("no response queued".into()))
        }
        async fn subscribe(&mut self, _topics: &[String]) -> Result<Vec<TopicSub>, Error> {
            Ok(Vec::new())
        }
        async fn unsubscribe(&mut self, _topics: &[String]) -> Result<Vec<String>, Error> {
            Ok(Vec::new())
        }
        async fn recv_data(&mut self) -> Result<(String, TopicFrame), Error> {
            Err(Error::Config("no topic data queued".into()))
        }
    }

    fn client_with(response: Response) -> FakeClient {
        FakeClient {
            request: None,
            response: Some(response),
        }
    }

    #[tokio::test]
    async fn call_sends_the_service_and_json_body() {
        let mut client = client_with(Response::ServiceResult {
            result: DynValue::Struct {
                type_name: "example_interfaces/srv/AddTwoInts_Response".into(),
                fields: vec![("sum".into(), DynValue::I64(42))],
            },
        });
        call(
            &mut client,
            "/add_two_ints".into(),
            r#"{"a": 20, "b": 22}"#.into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            client.request,
            Some(Request::CallService {
                service: "/add_two_ints".into(),
                request: r#"{"a": 20, "b": 22}"#.into(),
            })
        );
    }

    #[tokio::test]
    async fn call_propagates_the_agents_error() {
        let err = call(
            &mut client_with(Response::Error(
                "service '/x' is not in the agent's allow-list".into(),
            )),
            "/x".into(),
            "{}".into(),
            false,
        )
        .await
        .expect_err("an agent error response should fail");
        assert_eq!(
            err.to_string(),
            "service '/x' is not in the agent's allow-list"
        );
    }
}
