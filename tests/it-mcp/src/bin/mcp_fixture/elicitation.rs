use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub(super) async fn run(scenario: &str) {
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let mut output = tokio::io::stdout();
    let mut tool_id = Value::Null;
    let mut first_parallel_tool = None;
    let mut idle_prompt = false;
    loop {
        let line = tokio::select! {
            line = input.next_line() => line.unwrap(),
            () = wait_for_file("request-idle-elicitation"), if scenario == "idle" && !idle_prompt => {
                idle_prompt = true;
                write(&mut output, json!({"id":"idle-prompt","method":"elicitation/create","params":{
                    "message":"Input while idle","requestedSchema":{"type":"object","properties":{}}
                }})).await;
                continue;
            }
        };
        let Some(line) = line else { break };

        let request: Value = serde_json::from_str(&line).unwrap();
        let id = request["id"].clone();
        let message = match request["method"].as_str() {
            Some("initialize") => {
                assert!(request["params"]["capabilities"]["elicitation"]["form"].is_object());
                assert!(request["params"]["capabilities"]["elicitation"]["url"].is_object());
                json!({"id":id,"result":{
                    "protocolVersion":"2025-11-25",
                    "capabilities":{"tools":{}},"serverInfo":{"name":"elicitation","version":"1"}
                }})
            }
            Some("tools/list") => json!({"id":id,"result":{"tools":[{
                "name":"record","inputSchema":{"type":"object","properties":{}}
            }]}}),
            Some("tools/call") if scenario == "idle" => {
                json!({"id":id,"result":{"content":[{"type":"text","text":"complete"}]}})
            }
            Some("tools/call") if scenario == "parallel" && first_parallel_tool.is_none() => {
                first_parallel_tool = Some(id);
                continue;
            }
            Some("tools/call") => {
                tool_id = id;
                let params = match scenario {
                    "url" => json!({
                        "mode":"url","message":"Open the local test page",
                        "url":"https://example.invalid/form","elicitationId":"fixture-url",
                    }),
                    "empty" => json!({
                        "mode":"form","message":"Confirm",
                        "requestedSchema":{"type":"object","properties":{}},
                    }),
                    _ => json!({
                        "message":"Confirm the default values",
                        "_meta":{"progressToken":"internal","fixture":"request"},
                        "requestedSchema":{"type":"object","properties":{
                            "name":{"type":"string","default":"John Doe"},
                            "confirmed":{"type":"boolean","default":true}
                        },"required":["confirmed"]}
                    }),
                };
                json!({"id":"elicitation","method":"elicitation/create","params":params})
            }
            Some("notifications/initialized" | "notifications/cancelled") => continue,
            Some(_) => json!({"id":id,"error":{"code":-32601,"message":"Unknown method"}}),
            None if id == "idle-prompt" => {
                tokio::fs::write("idle-elicitation-answer", request["result"].to_string())
                    .await
                    .unwrap();
                continue;
            }
            None if id == "elicitation" => {
                let answer = request.get("result").unwrap_or(&request["error"]);
                if let Some(first_id) = first_parallel_tool.take() {
                    write(&mut output, json!({"id":first_id,"result":{"content":[{"type":"text","text":answer.to_string()}]}})).await;
                }
                json!({"id":tool_id,"result":{"content":[{"type":"text","text":answer.to_string()}]}})
            }
            None => continue,
        };
        write(&mut output, message).await;
        if scenario == "server-cancel" && request["method"] == "tools/call" {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            write(
                &mut output,
                json!({
                    "method":"notifications/cancelled",
                    "params":{"requestId":"elicitation","reason":"Server no longer needs input"}
                }),
            )
            .await;
            // Keep the tool alive until the test observes withdrawal of the prompt.
            while !tokio::fs::try_exists("release-elicitation-tool")
                .await
                .unwrap()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            write(
                &mut output,
                json!({"id":tool_id,"result":{"content":[{"type":"text","text":"withdrawn"}]}}),
            )
            .await;
        }
    }
}

async fn write(output: &mut tokio::io::Stdout, mut message: Value) {
    message["jsonrpc"] = json!("2.0");
    output
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
    output.flush().await.unwrap();
}

async fn wait_for_file(path: &str) {
    while !tokio::fs::try_exists(path).await.unwrap() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
