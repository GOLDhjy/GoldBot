use goldbot_core::{NoticeKind, refresh_failure_notice};
use gpui_kit::{
    component::{
        input::{Input, InputState},
        tooltip::Tooltip,
    },
    prelude::FluentBuilder,
    *,
};

use super::{Confirmation, Goldesk, Settings, card, hint};
use crate::{composer::Menu, style::*};

impl Settings {
    pub(super) fn pick_provider(&mut self, i: usize, w: &mut Window, cx: &mut Context<Goldesk>) {
        if self.busy {
            return;
        }
        self.provider = i;
        self.confirm = None;
        self.notice = None;
        let provider = &self.providers[i];
        self.name
            .update(cx, |s, cx| s.set_value(provider.model.clone(), w, cx));
        self.value
            .update(cx, |s, cx| s.set_value(provider.base_url.clone(), w, cx));
        // 新建一个输入实体，避免撤销历史把其他后端的凭据带回来。
        self.secret = cx.new(|cx| {
            InputState::new(w, cx)
                .masked(true)
                .placeholder(if provider.configured {
                    "已配置，留空保留原密钥"
                } else {
                    "输入 API Key"
                })
        });
        cx.notify();
    }

    pub(super) fn models(&self, p: Palette, cx: &mut Context<Goldesk>) -> Div {
        let provider = &self.providers[self.provider];
        let mut bar = row().gap_1().flex_wrap();
        for (i, v) in self.providers.iter().enumerate() {
            bar = bar.child(
                control(("provider", i), p)
                    .test_support()
                    .child(div().size(px(6.)).rounded_full().bg(if v.configured {
                        p.good
                    } else {
                        p.muted
                    }))
                    .child(v.name)
                    .when(self.provider == i, |el| el.bg(p.selected))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if let Some(s) = &mut this.ui.settings {
                            s.pick_provider(i, w, cx)
                        }
                    })),
            );
        }
        let mut models = row().gap_2().flex_wrap();
        for (i, m) in provider.models.iter().enumerate() {
            let name = m.clone();
            models = models.child(
                control(("preset", i), p)
                    .test_support()
                    .text_size(px(12.))
                    .bg(p.rail)
                    .child(name.clone())
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if let Some(s) = &this.ui.settings {
                            s.name.update(cx, |s, cx| s.set_value(name.clone(), w, cx));
                        }
                    })),
            );
        }
        let header = row()
            .gap_2()
            .child(provider.name)
            .when(provider.is_default, |el| el.child(hint("默认", p)))
            .child(div().flex_1())
            .when(provider.can_refresh && provider.configured, |el| {
                el.child(refresh_models_button(
                    self.provider,
                    provider.name,
                    false,
                    p,
                    cx,
                ))
            })
            .child(
                div()
                    .text_color(if provider.configured { p.good } else { p.warn })
                    .child(if provider.configured {
                        "已配置"
                    } else {
                        "缺少密钥"
                    }),
            );
        if !provider.editable {
            // models.toml 声明的通用供应商没有环境变量表单，只展示声明内容。
            let card = card(p)
                .child(header)
                .child("模型")
                .child(models)
                .child(hint(
                    "此供应商由数据目录的 models.toml 声明，只读。修改该文件后重启生效；密钥仍从 .env 读取。",
                    p,
                ));
            return col().gap_4().child(bar).child(card);
        }
        let mut form = card(p)
            .child(header)
            .child("模型 ID")
            .child(
                div()
                    .id("model-id")
                    .child(Input::new(&self.name))
                    .test_support(),
            )
            .child(models)
            .child("服务基础地址")
            .child(Input::new(&self.value))
            .child(hint("使用可信地址。程序自动附加 /chat/completions。", p))
            .child("API Key")
            .child(Input::new(&self.secret))
            .child(hint(
                "密钥保存在本机共享数据目录的 .env 中。终端和桌面共同使用。",
                p,
            ));
        if provider.environment_override {
            form = form.child(hint(
                "检测到进程环境变量。重启后，环境变量优先于文件里的值。",
                p,
            ));
        }
        form = form.child(
            row().justify_end().child(
                primary("save-provider", "保存并设为默认", p)
                    .on_click(cx.listener(|this, _, w, cx| save_provider(this, None, w, cx))),
            ),
        );
        col().gap_4().child(bar).child(form).child(hint(
            "保存后同步切换当前会话的模型。其他会话保留模型选择，共用各供应商的服务地址与凭据。",
            p,
        ))
    }
}

pub(crate) fn refresh_models_button(
    i: usize,
    name: &'static str,
    refreshing: bool,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> impl IntoElement + use<> {
    control(("refresh-models", i), p)
        .child(icon("refresh-cw", 14.))
        .child(if refreshing {
            format!("正在刷新 {name} 模型…")
        } else {
            format!("刷新 {name} 模型")
        })
        .tooltip(|w, cx| {
            Tooltip::new("使用已保存的地址和密钥。新模型未声明思考能力时使用服务端默认值。")
                .build(w, cx)
        })
        .on_click(cx.listener(move |this, _, _, cx| refresh_models(this, name, cx)))
        .test_support()
}

fn format_refresh_failure(
    name: &str,
    structured: Option<(NoticeKind, String)>,
    fallback: &str,
) -> (NoticeKind, String) {
    match structured {
        Some((kind, detail)) => (
            kind,
            format!("刷新 {name} 模型目录失败（内置目录仍可用）：{detail}"),
        ),
        None => (
            NoticeKind::General,
            format!("刷新 {name} 模型失败，{fallback}"),
        ),
    }
}

fn refresh_models(desk: &mut Goldesk, name: &'static str, cx: &mut Context<Goldesk>) {
    if desk.ui.picker.refreshing.is_some() || desk.ui.settings.as_ref().is_some_and(Settings::busy)
    {
        return;
    }
    if let Some(s) = &mut desk.ui.settings {
        s.notice = Some(format!("正在使用已保存的配置刷新 {name} 模型…"));
    }
    let engine = desk.engine.clone();
    let task = cx.spawn(async move |this, cx| {
        let result = engine.refresh_models(name).await;
        let _ = this.update(cx, |desk, cx| {
            desk.ui.picker.refreshing = None;
            let (kind, notice) = match result {
                Ok(count) => {
                    if desk.ui.menu == Some(Menu::Model) {
                        desk.start_picker(Menu::Model);
                    }
                    if let Some(s) = &mut desk.ui.settings
                        && s.page == super::Page::Models
                    {
                        // 不重填表单，保留尚未保存的地址、模型和密钥。
                        s.providers = desk.engine.provider_settings();
                    }
                    (
                        NoticeKind::General,
                        format!("已刷新 {name} 模型列表，发现 {count} 个模型。"),
                    )
                }
                Err(e) => {
                    let fallback = format!("{e:#}");
                    format_refresh_failure(name, refresh_failure_notice(&e), &fallback)
                }
            };
            if let Some(s) = &mut desk.ui.settings
                && s.page == super::Page::Models
            {
                s.notice = Some(notice);
            } else {
                desk.ui.set_notice(kind, notice);
            }
            cx.notify();
        });
    });
    desk.ui.picker.refreshing = Some((name, task));
    cx.notify();
}

pub(super) fn setup_model(
    desk: &mut Goldesk,
    name: &str,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    desk.show_settings(super::Page::Models, w, cx);
    if let Some(s) = &mut desk.ui.settings
        && let Some(i) = s.providers.iter().position(|v| v.name == name)
    {
        s.pick_provider(i, w, cx);
    }
}

pub(super) fn save_provider(
    desk: &mut Goldesk,
    confirmed: Option<String>,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    let updating_automation = desk.updating_automation();
    let any_running = desk
        .chats
        .values()
        .any(|c| c.handle.snapshot().running || c.history.submitting);
    let refreshing_picker = desk.ui.picker.refreshing.is_some();
    let Some(s) = &mut desk.ui.settings else {
        return;
    };
    if s.busy {
        return;
    }
    if refreshing_picker {
        s.notice = Some("请等模型列表刷新完成后再保存配置。".into());
        cx.notify();
        return;
    }
    if updating_automation || any_running {
        s.notice = Some("请等正在运行的任务结束，再修改共享凭据。".into());
        cx.notify();
        return;
    }
    let provider = &s.providers[s.provider];
    let name = provider.name;
    let model = s.name.read(cx).value().trim().to_owned();
    let base = s.value.read(cx).value().trim().to_owned();
    let key = s.secret.read(cx).value().trim().to_owned();
    if base != provider.base_url && confirmed.as_ref() != Some(&base) {
        s.confirm = Some(Confirmation::Endpoint(base));
        cx.notify();
        return;
    }
    s.busy = true;
    s.notice = None;
    let engine = desk.engine.clone();
    let task = cx.background_spawn(async move {
        engine
            .save_provider(
                name,
                &model,
                &base,
                (!key.is_empty()).then_some(key.as_str()),
            )
            .map_err(|e| e.to_string())
    });
    let handle = desk.chat().map(|c| c.handle.clone());
    cx.spawn_in(w, async move |this, cx| {
        let result = match task.await {
            Ok(model) => {
                let mut message = "已保存默认模型和本机配置".to_owned();
                if let Some(h) = &handle
                    && let Err(e) = h.set_model(model).await
                {
                    message = format!("配置已保存。当前会话切换模型失败，{e}");
                }
                Ok(message)
            }
            Err(e) => Err(e),
        };
        let _ = this.update_in(cx, |desk, w, cx| {
            if let Some(s) = &mut desk.ui.settings {
                s.busy = false;
                if result.is_ok() {
                    s.providers = desk.engine.provider_settings();
                    s.pick_provider(s.provider, w, cx);
                }
                s.notice = Some(result.unwrap_or_else(|e| e));
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldbot_core::{CoreConfig, CoreEngine};

    #[tokio::test]
    async fn refresh_failure_routes_typed_error_to_model_catalog_refresh_failed() {
        let dir =
            std::env::temp_dir().join(format!("goldesk-refresh-notice-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let engine = CoreEngine::start(CoreConfig::with_data_dir(&dir)).unwrap();
        let err = engine.refresh_models("unknown-provider").await.unwrap_err();
        let fallback = format!("{err:#}");
        let (kind, message) =
            format_refresh_failure("unknown-provider", refresh_failure_notice(&err), &fallback);
        assert_eq!(kind, NoticeKind::ModelCatalogRefreshFailed);
        assert!(message.contains("内置目录仍可用"), "{message}");

        // 非 ModelRefreshError 仍回落到 General。
        let (plain_kind, plain_msg) = format_refresh_failure("GLM", None, "任务中止");
        assert_eq!(plain_kind, NoticeKind::General);
        assert!(plain_msg.contains("任务中止"), "{plain_msg}");

        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
