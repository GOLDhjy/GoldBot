//! 验证同一份附件在模型请求、可见历史与恢复后的上下文中的不同表示。

use std::io::Cursor;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat};
use serde_json::{Value, json};

use super::Client;

fn attachment(format: ImageFormat) -> Value {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::new_rgb8(32, 32)
        .write_to(&mut bytes, format)
        .unwrap();
    json!({
        "type":"image", "mimeType":format.to_mime_type(), "data":STANDARD.encode(bytes.into_inner()),
        "uri":"file:///private-shot", "annotations":{"priority":0.75}, "_meta":{"note":"editor-only"}
    })
}

fn wire_image(block: &Value) -> Value {
    let url = format!(
        "data:{};base64,{}",
        block["mimeType"].as_str().unwrap(),
        block["data"].as_str().unwrap()
    );
    json!({"type":"image_url","image_url":{"url":url}})
}

fn select_model(c: &mut Client, id: &str, model: &str) {
    c.request(
        41,
        "session/set_config_option",
        json!({
            "sessionId":id, "configId":"model", "value":model
        }),
    );
}

#[test]
fn mixed_images_survive_replay_resume_and_switching_vision_models() {
    let mut c = Client::new();
    assert!(c.image_capable);
    let id = c.session("vision");
    let cwd = c.root.join("vision");
    let png = attachment(ImageFormat::Png);
    let jpg = attachment(ImageFormat::Jpeg);
    let before = json!({"type":"text","text":"原文[图片]对照"});
    let after = json!({"type":"text","text":"两张截图有什么不同？"});
    let input = json!([before, png, jpg, after]);
    c.request(3, "session/prompt", json!({"sessionId":id,"prompt":input}));
    let (stream, req) = c.accept();
    assert_eq!(req["model"], "deepseek-flash");
    let expected =
        json!({"role":"user","content":[before,wire_image(&png),wire_image(&jpg),after]});
    assert_eq!(req["messages"][1], expected);
    assert!(!req.to_string().contains("private-shot"));
    assert!(!req.to_string().contains("editor-only"));
    // 已经发出的图片不能因运行时切换模型而在后续步骤中丢失。
    select_model(&mut c, &id, "deepseek/deepseek-v4-pro");
    assert_eq!(c.recv()["error"]["code"], -32602);
    Client::reply(stream, "已对照");
    c.finished(3, "已对照");
    let before = c.history(&id);
    select_model(&mut c, &id, "mimo/mimo-v2-pro");
    assert_eq!(c.recv()["error"]["code"], -32602);
    assert_eq!(c.history(&id), before);

    c.request(4, "session/close", json!({"sessionId":id}));
    c.result(4);
    c.request(
        42,
        "session/load",
        json!({"sessionId":id, "cwd":cwd,"mcpServers":[], "configOptions":[
            {"configId":"model", "value":"deepseek/deepseek-v4-pro"}
        ]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32602);
    assert_eq!(c.history(&id), before);
    let (_, replay) = c.reload(&id, &cwd);
    for (event, block) in replay.iter().take(4).zip(input.as_array().unwrap()) {
        assert_eq!(event["sessionUpdate"], "user_message_chunk");
        assert_eq!(&event["content"], block);
    }
    assert_eq!(replay.len(), 5);
    select_model(&mut c, &id, "glm/glm-5.4");
    c.result(41);
    c.request(
        5,
        "session/resume",
        json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
    );
    c.result(5);
    c.prompt(6, &id, "继续");
    let (stream, req) = c.accept();
    assert_eq!(req["model"], "glm-5.4");
    assert_eq!(req["messages"][1], expected);
    assert_eq!(req["messages"][3]["content"], "继续");
    Client::reply(stream, "好");
    c.finished(6, "好");
}

#[test]
fn terminal_continuation_keeps_image_input_for_the_next_editor_turn() {
    let mut c = Client::new();
    let id = c.session("terminal-shot");
    let cwd = c.root.join("terminal-shot");
    let png = attachment(ImageFormat::Png);
    c.request(3, "session/prompt", json!({"sessionId":id,"prompt":[png]}));
    c.answer("已阅");
    c.finished(3, "已阅");
    c.request(4, "session/close", json!({"sessionId":id}));
    c.result(4);

    // 换一台未启用视觉的终端时，已有图片不能静默降级成文字或生成失败轮次。
    let before = c.history(&id);
    let denied = c
        .terminal(&cwd)
        .env("GOLDBOT_IMAGE_MODELS", "")
        .env("API_TIMEOUT_MS", "500")
        .args(["--session", &id, "-p", "blocked"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("图片"));
    assert!(c.model.accept().is_err());
    assert_eq!(c.history(&id), before);

    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "continue"])
        .spawn()
        .unwrap();
    let history = c.answer("continued");
    assert_eq!(history[1]["content"], json!([wire_image(&png)]));
    super::session::terminal_done(child, "continued");
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay[0]["content"], png);
    assert_eq!(replay[3]["content"]["text"], "continued");
    c.prompt(5, &id, "再看一次");
    let history = c.answer("好");
    assert_eq!(history[1]["content"], json!([wire_image(&png)]));
    c.finished(5, "好");
}

#[test]
fn image_only_and_question_answer_are_sent_as_structured_input() {
    let mut c = Client::configured(
        None,
        &[("KIMI_API_KEY", "local-key"), ("LLM_PROVIDER", "kimi")],
    );
    let id = c.session("shots");
    let photo = attachment(ImageFormat::WebP);
    c.request(
        3,
        "session/prompt",
        json!({"sessionId":id,"prompt":[photo]}),
    );
    let messages = c.tool(
        "question",
        json!({"text":"再附一张","options":["稍后"],"allow_custom":true}),
    );
    assert_eq!(messages[1]["content"], json!([wire_image(&photo)]));
    c.finished(3, "再附一张\n- 稍后");
    c.request(4, "session/list", json!({}));
    assert_eq!(c.result(4)["sessions"][0]["title"], "图片附件");
    c.request(
        5,
        "session/prompt",
        json!({"sessionId":id,"prompt":[photo]}),
    );
    let messages = c.answer("完成");
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        json!([{"type":"text","text":"[回答]: "},wire_image(&photo)])
    );
    c.finished(5, "完成");
}

#[test]
fn mimo_vision_models_accept_inline_images() {
    let mut c = Client::configured(
        None,
        &[
            ("BIGMODEL_API_KEY", ""),
            ("DEEPSEEK_API_KEY", ""),
            ("LLM_PROVIDER", "mimo"),
            ("MIMO_MODEL", ""),
        ],
    );
    assert!(c.image_capable);
    let id = c.session("mimo-vision");
    let photo = attachment(ImageFormat::Png);
    c.request(
        3,
        "session/prompt",
        json!({"sessionId":id,"prompt":[photo]}),
    );
    let (stream, req) = c.accept();
    assert_eq!(req["model"], "mimo-v2.6-pro");
    assert_eq!(req["messages"][1]["content"], json!([wire_image(&photo)]));
    Client::reply(stream, "好");
    c.finished(3, "好");

    // 已有图片的会话只允许切换到兼容模型。
    for model in ["mimo/mimo-v2.6-flash", "mimo/mimo-v2.6-pro-ultraspeed"] {
        select_model(&mut c, &id, model);
        c.result(41);
    }
}

#[test]
fn image_capability_depends_on_available_models_and_checks_the_selected_model() {
    let photo = attachment(ImageFormat::Png);
    let unavailable = Client::configured(
        None,
        &[
            ("BIGMODEL_API_KEY", ""),
            ("DEEPSEEK_API_KEY", ""),
            ("MIMO_API_KEY", ""),
        ],
    );
    assert!(!unavailable.image_capable);
    let mut c = Client::configured(None, &[("GOLDBOT_IMAGE_MODELS", " mimo/mimo-v2-pro ")]);
    assert!(c.image_capable);
    let id = c.session("gateway");
    let before = c.history(&id);
    c.request(
        3,
        "session/prompt",
        json!({"sessionId":id, "prompt":[photo]}),
    );
    let error = c.recv();
    assert_eq!(error["error"]["code"], -32602);
    assert!(error["error"]["message"].as_str().unwrap().contains("模型"));
    assert!(!error.to_string().contains("private-shot"));
    assert!(c.model.accept().is_err());
    assert_eq!(c.history(&id), before);
    select_model(&mut c, &id, "mimo/mimo-v2-pro");
    c.result(41);
    c.request(
        4,
        "session/prompt",
        json!({"sessionId":id, "prompt":[photo]}),
    );
    let messages = c.answer("成功");
    assert_eq!(messages[1]["content"], json!([wire_image(&photo)]));
    c.finished(4, "成功");
}

#[test]
fn invalid_images_never_leave_a_partial_turn_or_leak_payloads() {
    let mut c = Client::new();
    let id = c.session("limits");
    let before = c.history(&id);
    let png = attachment(ImageFormat::Png);
    let mut mismatch = png.clone();
    mismatch["mimeType"] = json!("image/jpeg");
    let mut oversize = png.clone();
    oversize["data"] = json!("A".repeat(6 * 1024 * 1024));
    let cases = [
        vec![json!({"type":"image","mimeType":"image/png","data":"!not-base64"})],
        vec![json!({"type":"image","mimeType":"image/svg+xml","data":"AQID"})],
        vec![mismatch],
        vec![png; 5],
        vec![oversize],
    ];
    for mut blocks in cases {
        blocks.insert(0, json!({"type":"text","text":"不能保留"}));
        c.request(3, "session/prompt", json!({"sessionId":id,"prompt":blocks}));
        let reply = c.recv();
        assert_eq!(reply["error"]["code"], -32602);
        assert!(!reply.to_string().contains("private-shot"));
        assert!(!reply.to_string().contains("not-base64"));
        assert!(reply.to_string().len() < 512);
    }
    assert_eq!(before, c.history(&id));
    assert!(c.model.accept().is_err());
}

#[test]
fn compaction_describes_old_images_without_serializing_base64_as_text() {
    let mut c = Client::configured(None, &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "100")]);
    let id = c.session("compact-images");
    let photo = attachment(ImageFormat::Png);
    c.request(
        3,
        "session/prompt",
        json!({"sessionId":id,"prompt":[photo]}),
    );
    let original = "已阅，准备核对截图中的控件。".repeat(20);
    c.answer(&original);
    c.finished(3, &original);
    for i in 4..=5 {
        c.prompt(i, &id, "补充");
        c.answer("确认");
        c.finished(i, "确认");
    }
    c.prompt(6, &id, "继续");
    let (stream, req) = c.accept();
    assert!(req.get("tools").is_none());
    let parts = &req["messages"][1]["content"];
    assert_eq!(parts[1], wire_image(&photo));
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.contains("[图片]"));
    assert!(!text.contains(photo["data"].as_str().unwrap()));
    Client::reply(stream, "截图显示登录框");
    let messages = c.answer("完成");
    assert!(messages.to_string().contains("截图显示登录框"));
    assert!(
        !messages
            .to_string()
            .contains(photo["data"].as_str().unwrap())
    );
    c.finished(6, "完成");
    // 已压缩的图片只用于回放，不能阻止用户切换到纯文本模型。
    select_model(&mut c, &id, "deepseek/deepseek-v4-pro");
    c.result(41);
    let (_, history) = c.reload(&id, &c.root.join("compact-images"));
    assert_eq!(history[0]["content"], photo);
    c.prompt(7, &id, "接着说");
    let (stream, req) = c.accept();
    assert_eq!(req["model"], "deepseek-v4-pro");
    assert!(!req.to_string().contains(photo["data"].as_str().unwrap()));
    assert!(req.get("tools").is_none());
    // 新旧片段分开处理，换模后也不能再次压缩先前生成的图片摘要。
    assert!(req.to_string().contains(&original));
    assert!(!req.to_string().contains("截图显示登录框"));
    Client::reply(stream, "已核对控件");
    let messages = c.answer("结束").to_string();
    assert_eq!(messages.matches("截图显示登录框").count(), 1);
    assert!(messages.contains("已核对控件"));
    assert!(!messages.contains(&original));
    assert!(!messages.contains(photo["data"].as_str().unwrap()));
    c.finished(7, "结束");
}

#[test]
fn repeated_attachments_compact_old_turns_even_with_room_for_more_tokens() {
    let mut c = Client::new();
    let id = c.session("many-shots");
    let first = attachment(ImageFormat::Jpeg);
    let second = attachment(ImageFormat::Png);
    let last = attachment(ImageFormat::WebP);
    for (i, image) in [(3, &first), (4, &second)] {
        c.request(
            i,
            "session/prompt",
            json!({"sessionId":id,"prompt":vec![image;4]}),
        );
        c.answer("已阅");
        c.finished(i, "已阅");
    }
    c.request(5, "session/prompt", json!({"sessionId":id,"prompt":[last]}));
    let (stream, req) = c.accept();
    assert!(req.get("tools").is_none());
    let parts = req["messages"][1]["content"].as_array().unwrap();
    assert_eq!(parts[1..], vec![wire_image(&first); 4]);
    assert!(!req.to_string().contains(last["data"].as_str().unwrap()));
    Client::reply(stream, "旧图片摘要");
    let messages = c.answer("好");
    assert!(
        messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("旧图片摘要")
    );
    assert_eq!(messages[2]["content"], json!(vec![wire_image(&second); 4]));
    assert_eq!(messages[4]["content"], json!([wire_image(&last)]));
    c.finished(5, "好");
}

#[test]
fn embedded_text_replays_as_a_resource_and_restores_as_user_context() {
    let mut c = Client::new();
    let id = c.session("embedded");
    let cwd = c.root.join("embedded");
    let resource = json!({
        "type":"resource",
        "resource":{
            "uri":"untitled:notes",
            "mimeType":"text/markdown",
            "text":"## 草稿\n未保存的内容",
            "_meta":{"editor":"inner-private"}
        },
        "annotations":{"priority":0.75},
        "_meta":{"editor":"outer-private"}
    });
    let text = json!({"type":"text","text":"解释这份草稿\n再与引用对照"});
    let link = json!({"type":"resource_link","name":"参考","uri":"file:///ref.md"});
    c.request(
        3,
        "session/prompt",
        json!({"sessionId":id,"prompt":[resource,text,link]}),
    );
    let messages = c.answer("已对照");
    assert_eq!(messages[1]["role"], "user");
    let body = messages[1]["content"].as_str().unwrap();
    assert!(body.contains("untitled:notes (text/markdown)"));
    assert!(body.contains("## 草稿\n未保存的内容"));
    assert!(body.find("未保存的内容").unwrap() < body.find("解释这份草稿").unwrap());
    assert!(body.find("解释这份草稿").unwrap() < body.find("file:///ref.md").unwrap());
    assert!(!messages.to_string().contains("-private"));
    assert!(!messages[0].to_string().contains("未保存的内容"));
    c.finished(3, "已对照");

    c.request(4, "session/list", json!({"cwd":cwd}));
    assert_eq!(c.result(4)["sessions"][0]["title"], "解释这份草稿");
    c.request(5, "session/close", json!({"sessionId":id}));
    c.result(5);
    c.request(
        6,
        "session/load",
        json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
    );
    for block in [resource, text, link] {
        assert_eq!(c.update("user_message_chunk")["content"], block);
    }
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "已对照");
    c.result(6);
    c.prompt(7, &id, "继续");
    assert_eq!(c.answer("完成")[1], messages[1]);
    c.finished(7, "完成");
}

#[test]
fn invalid_attachments_reject_the_whole_prompt_without_starting_a_turn() {
    let mut c = Client::new();
    let id = c.session("attachments");
    let blob = json!({"type":"resource","resource":{"uri":"file:///secret","blob":"AQID"}});
    let image = json!({"type":"image","data":"AQID","mimeType":"image/png"});
    let audio = json!({"type":"audio","data":"AQID","mimeType":"audio/wav"});
    let oversized = json!({"type":"resource","resource":{"uri":"untitled:large","text":"x".repeat(256 * 1024)}});
    for (n, block) in [blob, image, audio, oversized].into_iter().enumerate() {
        c.request(
            3 + n as u64,
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"无效请求"},block]}),
        );
        let response = c.recv();
        assert_eq!(response["error"]["code"], -32602);
        assert!(!response.to_string().contains("AQID"));
        assert!(response.to_string().len() < 512);
        if n == 0 {
            assert!(
                response["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("二进制")
            );
        }
    }
    assert!(c.model.accept().is_err());
    let resource = json!({"type":"resource","resource":{"uri":"untitled:a","text":"只有附件"}});
    c.request(
        7,
        "session/prompt",
        json!({"sessionId":id,"prompt":[resource]}),
    );
    let messages = c.answer("已读");
    assert!(!messages.to_string().contains("无效请求"));
    assert!(
        messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("只有附件")
    );
    c.finished(7, "已读");
    c.request(8, "session/list", json!({"cwd":c.root.join("attachments")}));
    assert_eq!(c.result(8)["sessions"][0]["title"], "内嵌文本资源");
}
