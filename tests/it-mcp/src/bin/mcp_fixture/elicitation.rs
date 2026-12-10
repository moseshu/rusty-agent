use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub(super) async fn run(scenario: &str) {
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let mut output = tokio::io::stdout();
    let mut tool_id = Value::Null;
    let mut first_parallel_tool = None;
    let mut idle_prompt = false;
    let mut openai_form = false;
    let idle = matches!(scenario, "idle" | "strict-idle");
    loop {
        let line = tokio::select! {
            line = input.next_line() => line.unwrap(),
            () = wait_for_file("request-idle-elicitation"), if idle && !idle_prompt => {
                idle_prompt = true;
                let mut params = json!({
                    "message":"Input while idle","requestedSchema":{"type":"object","properties":{}}
                });
                if scenario == "strict-idle" {
                    params["_meta"] = json!({"codex_strict_auto_review":true});
                }
                write(&mut output, json!({"id":"idle-prompt","method":"elicitation/create","params":params})).await;
                continue;
            }
        };
        let Some(line) = line else { break };

        let request: Value = serde_json::from_str(&line).unwrap();
        let id = request["id"].clone();
        let message = match request["method"].as_str() {
            Some("initialize") => {
                openai_form =
                    request["params"]["capabilities"]["extensions"]["openai/form"].is_object();
                if scenario != "extensions-only" {
                    assert!(request["params"]["capabilities"]["elicitation"]["form"].is_object());
                    assert!(request["params"]["capabilities"]["elicitation"]["url"].is_object());
                }
                // Extension scenarios run in the test's home, where tests read the extensions
                // the client advertised.
                if scenario.starts_with("openai-") || scenario == "extensions-only" {
                    tokio::fs::write(
                        "initialize-extensions",
                        request["params"]["capabilities"]["extensions"].to_string(),
                    )
                    .await
                    .unwrap();
                }
                json!({"id":id,"result":{
                    "protocolVersion":"2025-11-25",
                    "capabilities":{"tools":{}},"serverInfo":{"name":"elicitation","version":"1"}
                }})
            }
            Some("tools/list") => {
                let mut tools = vec![json!({
                    "name":"record","inputSchema":{"type":"object","properties":{}}
                })];
                // The tool list depends on the advertised extensions.
                if openai_form {
                    tools.push(json!({
                        "name":"pick_template","inputSchema":{"type":"object","properties":{}}
                    }));
                }
                json!({"id":id,"result":{"tools":tools}})
            }
            Some("tools/call") if idle => {
                json!({"id":id,"result":{"content":[{"type":"text","text":"complete"}]}})
            }
            Some("tools/call") if scenario == "parallel" && first_parallel_tool.is_none() => {
                first_parallel_tool = Some(id);
                continue;
            }
            Some("tools/call") => {
                tool_id = id;
                let (method, params) = match scenario {
                    "openai-form" => (
                        "openai/form",
                        json!({
                            "message":"Choose a template",
                            "requestedSchema":{"type":"object","properties":{
                                "template":{"type":"openai/imagePicker","title":"Template","items":[
                                    {"id":"monthly-review","title":"Monthly review"}
                                ]}
                            },"required":["template"]},
                        }),
                    ),
                    "openai-elicitation-form" => (
                        "openai/elicitation/create",
                        json!({
                            "mode":"form","_meta":{"example/request":"template-picker"},
                            "message":"Choose a template",
                            "requestedSchema":{"type":"object","properties":{
                                "template":{"type":"string","title":"Template"}
                            },"required":["template"]},
                        }),
                    ),
                    "strict" | "strict-persistent" => {
                        let mut meta = json!({"codex_strict_auto_review":true});
                        if scenario == "strict-persistent" {
                            meta["persist"] = json!("session");
                        }
                        (
                            "elicitation/create",
                            json!({
                                "mode":"form","message":"Strict automated review","_meta":meta,
                                "requestedSchema":{"type":"object","properties":{}},
                            }),
                        )
                    }
                    _ => (
                        "elicitation/create",
                        match scenario {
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
                        },
                    ),
                };
                json!({"id":"elicitation","method":method,"params":params})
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
