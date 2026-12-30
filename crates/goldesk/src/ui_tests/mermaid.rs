use super::*;

const FLOWCHART_MARKDOWN: &str = r#"运行时分层如下：

```mermaid
flowchart LR
    T["GoldBot · TUI / -p"] --> C
    D["goldesk · GPUI Kit"] --> C
    A["goldbot-acp / goldbot acp"] --> C
    subgraph Core["goldbot-core"]
        C["CoreEngine · core/mod.rs"] --> H["SessionHandle + SessionActor · core/handle.rs"]
        H --> R["AgentRuntime / AgentState · agent/"]
        R --> L["LLMProvider · spec / catalog / request / response"]
        R --> TL["tools · 文件、Shell、MCP、Git、搜索"]
        R --> SA["sub_agent / dag / verification"]
        H --> S["SessionManager / Session / SessionStore · session/"]
    end
    S --> F[("~/.goldbot · sessions、memory、models.toml、mcp_servers.json")]
```

以上是完整调用链。"#;

const FLOWCHART_BODY: &str = r#"flowchart LR
    T["GoldBot · TUI / -p"] --> C
    D["goldesk · GPUI Kit"] --> C
    A["goldbot-acp / goldbot acp"] --> C
    subgraph Core["goldbot-core"]
        C["CoreEngine · core/mod.rs"] --> H["SessionHandle + SessionActor · core/handle.rs"]
        H --> R["AgentRuntime / AgentState · agent/"]
        R --> L["LLMProvider · spec / catalog / request / response"]
        R --> TL["tools · 文件、Shell、MCP、Git、搜索"]
        R --> SA["sub_agent / dag / verification"]
        H --> S["SessionManager / Session / SessionStore · session/"]
    end
    S --> F[("~/.goldbot · sessions、memory、models.toml、mcp_servers.json")]"#;

#[gpui_kit::test]
fn mermaid_flowchart_renders_diagram_toggles_source_and_opens_preview(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let hash = crate::mermaid::block_hash(FLOWCHART_BODY);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![
                    CoreEvent::TurnStarted {
                        input: vec![HistoryItem::UserText {
                            text: "画出架构图".into(),
                        }],
                    },
                    CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                        text: FLOWCHART_MARKDOWN.into(),
                    }),
                    CoreEvent::TurnFinished {
                        final_reply: None,
                        status: TurnStatus::Completed,
                        duration_ms: Some(800),
                    },
                ],
                cx,
            );
        });
        w.render_frame(cx);

        assert!(w.find(("mermaid-card", hash)).visible());
        assert!(w.find(("mermaid-diagram", hash)).visible());
        assert!(w.try_find(("mermaid-raw", hash)).is_none());

        // 切换到源码视图再切回图表视图。
        w.click(("mermaid-toggle", hash), cx);
        w.render_frame(cx);
        assert!(w.find(("mermaid-raw", hash)).visible());
        assert!(w.try_find(("mermaid-diagram", hash)).is_none());

        w.click(("mermaid-toggle", hash), cx);
        w.render_frame(cx);
        assert!(w.find(("mermaid-diagram", hash)).visible());

        // 点击图表打开全屏预览，按 Escape 关闭。
        w.click(("mermaid-diagram", hash), cx);
        w.render_frame(cx);
        assert!(w.find("preview-image").visible());

        w.press("escape", cx);
        w.render_frame(cx);
        assert!(w.try_find("preview-image").is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn unclosed_streaming_and_invalid_mermaid_fall_back_to_code_block(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let partial = "```mermaid\nflowchart LR\n    A --> B";
    let invalid = "```mermaid\nnot a valid mermaid diagram %%%\n```";
    let partial_hash = crate::mermaid::block_hash("flowchart LR\n    A --> B");
    let invalid_hash = crate::mermaid::block_hash("not a valid mermaid diagram %%%");

    let id = host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![
                    CoreEvent::TurnStarted { input: vec![] },
                    CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                        text: format!("{partial}\n"),
                    }),
                ],
                cx,
            );
        });
        w.render_frame(cx);
        assert!(w.try_find(("mermaid-card", partial_hash)).is_none());

        // 补齐闭合围栏后追加无效块并结束本轮。
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![
                    CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                        text: "```\n\n".into(),
                    }),
                    CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                        text: invalid.into(),
                    }),
                    CoreEvent::TurnFinished {
                        final_reply: None,
                        status: TurnStatus::Completed,
                        duration_ms: None,
                    },
                ],
                cx,
            );
        });
        w.render_frame(cx);
        id
    });
    let _ = id;
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.find(("mermaid-card", partial_hash)).visible());
        assert!(w.find(("mermaid-diagram", partial_hash)).visible());
        // 语法错误的块回退为普通代码块，不渲染 mermaid-card。
        assert!(w.try_find(("mermaid-card", invalid_hash)).is_none());
    });
    host.close(cx);
}
