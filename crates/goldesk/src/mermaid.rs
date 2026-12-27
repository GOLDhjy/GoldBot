//! 纯 Rust Mermaid 图表渲染适配器（基于 `merman` + GPUI 原生 `SvgRenderer`）。
//! 流式未闭合代码块或语法错误时自动回退为普通代码展示，并缓存 SVG 与 HiDPI 光栅图。

use std::{
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::{
    component::{
        Theme,
        text::{MarkdownExtensions, MarkdownNode, MarkdownParseContext, markdown_ast},
        tooltip::Tooltip,
    },
    *,
};
use merman::{
    MermaidConfig, Renderer,
    svg::{SvgOutputProfile, SvgPipeline},
    theme::{Appearance, BuiltinPreset, Color},
};

use crate::{Goldesk, conversation::copy_button, image_preview, style::*};

const NODE_NAME: &str = "mermaid";
const SVG_CACHE_CAPACITY: usize = 64;
const RASTER_CACHE_CAPACITY: usize = 64;
const MAX_DISPLAY_WIDTH: f32 = 680.;
const MAX_DISPLAY_HEIGHT: f32 = 460.;
const MAX_TEXTURE_DIM: f32 = 3072.;

static CURRENT_DARK: AtomicBool = AtomicBool::new(false);

/// 记录当前桌面明暗主题，使后台 Markdown 解析阶段尽量直接命中当前主题缓存。
pub(crate) fn sync_theme(dark: bool) {
    CURRENT_DARK.store(dark, Ordering::Relaxed);
}

#[derive(Clone)]
struct MermaidBlockData {
    source: SharedString,
    hash: u64,
}

#[derive(Clone)]
pub(crate) struct RenderedSvg {
    pub svg: Arc<str>,
    pub width: f32,
    pub height: f32,
}

struct BoundedCache<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K: Eq + Hash + Clone, V: Clone> BoundedCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn get(&self, key: &K) -> Option<V> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: K, value: V) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.map.entry(key.clone())
        {
            entry.insert(value);
            return;
        }
        if self.order.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }
}

fn site_config() -> MermaidConfig {
    MermaidConfig::from_value(serde_json::json!({
        "htmlLabels": false,
        "flowchart": { "htmlLabels": false }
    }))
}

fn canvas_background(dark: bool) -> Color {
    if dark {
        Color::rgb(0x18, 0x18, 0x18)
    } else {
        Color::rgb(0xff, 0xff, 0xff)
    }
}

fn compact_renderer_for(dark: bool) -> &'static Renderer {
    static LIGHT: OnceLock<Renderer> = OnceLock::new();
    static DARK: OnceLock<Renderer> = OnceLock::new();
    let slot = if dark { &DARK } else { &LIGHT };
    slot.get_or_init(|| {
        let appearance = if dark {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        Renderer::builder()
            .fast_defaults()
            .with_site_config(site_config())
            .with_output_profile(SvgOutputProfile::NativeCompact)
            .with_theme_preset(BuiltinPreset::Studio, Some(appearance))
            .with_background(canvas_background(dark))
            .build()
            .expect("merman NativeCompact 渲染器初始化不应失败")
    })
}

fn resvg_fallback_renderer_for(dark: bool) -> &'static Renderer {
    static LIGHT: OnceLock<Renderer> = OnceLock::new();
    static DARK: OnceLock<Renderer> = OnceLock::new();
    let slot = if dark { &DARK } else { &LIGHT };
    slot.get_or_init(|| {
        let appearance = if dark {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        Renderer::builder()
            .with_site_config(site_config())
            .with_theme_preset(BuiltinPreset::Studio, Some(appearance))
            .with_background(canvas_background(dark))
            .with_svg_pipeline(SvgPipeline::resvg_safe())
            .build()
            .expect("merman resvg_safe 兜底渲染器初始化不应失败")
    })
}

fn render_mermaid_svg(source: &str, dark: bool) -> Result<merman::SvgOutput, merman::RenderError> {
    compact_renderer_for(dark)
        .render_svg(source)
        .or_else(|_| resvg_fallback_renderer_for(dark).render_svg(source))
}

fn source_hash(source: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
pub(crate) fn block_hash(source: &str) -> u64 {
    source_hash(source.trim())
}

type SvgCache = BoundedCache<(bool, String), Option<RenderedSvg>>;
type RasterCache = BoundedCache<(u64, bool, u32), Arc<RenderImage>>;

/// 渲染并缓存 Mermaid 源码对应的 resvg 兼容 SVG（缓存键包含明暗主题与源码原文）。
pub(crate) fn render_svg_cached(source: &str, dark: bool) -> Option<RenderedSvg> {
    static CACHE: LazyLock<Mutex<SvgCache>> =
        LazyLock::new(|| Mutex::new(BoundedCache::new(SVG_CACHE_CAPACITY)));

    let key = (dark, source.to_owned());
    if let Ok(cache) = CACHE.lock()
        && let Some(hit) = cache.get(&key)
    {
        return hit;
    }

    let rendered = render_mermaid_svg(source, dark).ok().map(|output| {
        let svg = output.svg();
        let (width, height) = parse_svg_dimensions(svg).unwrap_or((640., 360.));
        RenderedSvg {
            svg: Arc::from(svg),
            width: width.max(1.),
            height: height.max(1.),
        }
    });

    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, rendered.clone());
    }
    rendered
}

fn rasterize_cached(
    hash: u64,
    dark: bool,
    rendered: &RenderedSvg,
    window: &Window,
    cx: &App,
) -> Option<Arc<RenderImage>> {
    static RASTER: LazyLock<Mutex<RasterCache>> =
        LazyLock::new(|| Mutex::new(BoundedCache::new(RASTER_CACHE_CAPACITY)));

    let max_dim = rendered.width.max(rendered.height).max(1.);
    let target_scale = window.scale_factor().clamp(2.0, 4.0);
    let max_safe_scale = (MAX_TEXTURE_DIM / max_dim).clamp(1.0, 4.0);
    let scale = target_scale.min(max_safe_scale);
    let scale_key = (scale * 100.0).round() as u32;
    let key = (hash, dark, scale_key);

    if let Ok(cache) = RASTER.lock()
        && let Some(hit) = cache.get(&key)
    {
        return Some(hit);
    }

    let image = cx
        .svg_renderer()
        .render_single_frame(rendered.svg.as_bytes(), scale)
        .ok()?;
    if let Ok(mut cache) = RASTER.lock() {
        cache.insert(key, image.clone());
    }
    Some(image)
}

/// 仅当围栏代码块已闭合时才尝试转成图表，避免流式生成中途反复报错或闪烁。
fn is_closed_fence(raw_markdown: &str) -> bool {
    let mut lines = raw_markdown.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    let trimmed_open = first.trim_start_matches(' ');
    let fence_char = match trimmed_open.as_bytes().first().copied() {
        Some(b'`') => '`',
        Some(b'~') => '~',
        _ => return false,
    };
    let fence_len = trimmed_open
        .chars()
        .take_while(|&ch| ch == fence_char)
        .count();
    if fence_len < 3 {
        return false;
    }
    let Some(last) = lines.rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let trimmed_close = last.trim();
    let close_len = trimmed_close
        .chars()
        .take_while(|&ch| ch == fence_char)
        .count();
    close_len >= fence_len && trimmed_close.len() == close_len
}

fn parse_mermaid_node(
    node: &markdown_ast::Node,
    cx: &MarkdownParseContext<'_>,
) -> Option<MarkdownNode> {
    let markdown_ast::Node::Code(code) = node else {
        return None;
    };
    if !code
        .lang
        .as_deref()
        .is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid"))
    {
        return None;
    }
    let trimmed = code.value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_md = cx.node_source(node)?;
    if !is_closed_fence(raw_md) {
        return None;
    }

    // 预校验并填充当前主题缓存；若语法无效或不受支持，返回 None 以回退为普通代码块。
    let dark = CURRENT_DARK.load(Ordering::Relaxed);
    render_svg_cached(trimmed, dark)?;

    let hash = source_hash(trimmed);
    let data = MermaidBlockData {
        source: SharedString::from(code.value.clone()),
        hash,
    };
    Some(
        MarkdownNode::new(NODE_NAME, data)
            .text(code.value.clone())
            .markdown(raw_md)
            .accessibility_label("Mermaid 图表"),
    )
}

/// 构建带 Mermaid 图表扩展的 `MarkdownExtensions`。
/// 每次渲染使用稳定的解析器配置，并允许传入 `Goldesk` 弱引用以支持点击放大预览。
pub(crate) fn markdown_extensions(desk: Option<WeakEntity<Goldesk>>) -> MarkdownExtensions {
    MarkdownExtensions::default()
        .block_parser(parse_mermaid_node)
        .block_renderer(NODE_NAME, move |node, window, cx| {
            render_mermaid_block(node, desk.clone(), window, cx)
        })
}

fn render_mermaid_block(
    node: &MarkdownNode,
    desk: Option<WeakEntity<Goldesk>>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let Some(data) = node.data::<MermaidBlockData>() else {
        return div().into_any_element();
    };
    let dark = Theme::global(cx).is_dark();
    sync_theme(dark);
    let p = Palette::get(cx);
    let show_source = window.use_keyed_state(("mermaid-source", data.hash), cx, |_, _| false);
    let showing_source = *show_source.read(cx);

    let rendered = render_svg_cached(data.source.trim(), dark);
    let raster = rendered
        .as_ref()
        .and_then(|svg| rasterize_cached(data.hash, dark, svg, window, cx));

    let toggle_state = show_source.clone();
    let toggle_btn = control(("mermaid-toggle", data.hash), p)
        .h(px(26.))
        .px_2()
        .gap_1()
        .text_size(px(12.))
        .text_color(p.muted)
        .child(icon(
            if showing_source {
                "list-tree"
            } else {
                "square-code"
            },
            13.,
        ))
        .child(if showing_source { "图表" } else { "源码" })
        .on_click(move |_, _, cx| {
            toggle_state.update(cx, |flag, cx| {
                *flag = !*flag;
                cx.notify();
            });
        })
        .test_support();

    let header = row()
        .w_full()
        .px_3()
        .py_1()
        .gap_2()
        .border_b_1()
        .border_color(p.line)
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.muted)
                .child("Mermaid"),
        )
        .child(div().flex_1())
        .child(toggle_btn)
        .child(copy_button(("mermaid-copy", data.hash), data.source.to_string(), p).h(px(26.)));

    let mut card = col()
        .id(("mermaid-card", data.hash))
        .w_full()
        .my_2()
        .rounded_lg()
        .border_1()
        .border_color(p.line)
        .bg(p.rail)
        .overflow_hidden()
        .child(header);

    if showing_source || raster.is_none() {
        card = card.child(
            div()
                .id(("mermaid-raw", data.hash))
                .w_full()
                .p_3()
                .overflow_x_scroll()
                .font_family(mono())
                .text_size(px(12.5))
                .text_color(p.text)
                .child(data.source.clone())
                .test_support(),
        );
    } else if let (Some(svg), Some(image)) = (rendered, raster) {
        let (display_w, display_h) = fit_dimensions(svg.width, svg.height);
        let mut preview = div()
            .id(("mermaid-diagram", data.hash))
            .w_full()
            .p_3()
            .bg(p.bg)
            .flex()
            .justify_center()
            .items_center()
            .child(
                img(image.clone())
                    .w(px(display_w))
                    .max_w_full()
                    .h(px(display_h))
                    .object_fit(ObjectFit::Contain),
            );
        if let Some(weak) = desk {
            preview = preview
                .cursor_pointer()
                .tooltip(|w, cx| Tooltip::new("点击查看大图").build(w, cx))
                .on_mouse_down(MouseButton::Left, |_, w, cx| {
                    w.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, w, cx| {
                    let _ = weak.update(cx, |desk, cx| {
                        image_preview::open(desk, ImageSource::Render(image.clone()), w, cx);
                    });
                    cx.stop_propagation();
                });
        }
        card = card.child(preview.test_support());
    }

    card.test_support().into_any_element()
}

fn fit_dimensions(width: f32, height: f32) -> (f32, f32) {
    let w = width.max(1.);
    let h = height.max(1.);
    let scale = (MAX_DISPLAY_WIDTH / w).min(MAX_DISPLAY_HEIGHT / h).min(1.0);
    ((w * scale).max(48.), (h * scale).max(48.))
}

fn parse_svg_dimensions(svg: &str) -> Option<(f32, f32)> {
    let start = svg.find("<svg")?;
    let end = svg[start..].find('>')? + start;
    let tag = &svg[start..end];
    if let Some(view_box) = extract_attr(tag, "viewBox") {
        let nums: Vec<f32> = view_box
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.parse::<f32>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 0. && nums[3] > 0. {
            return Some((nums[2], nums[3]));
        }
    }
    let width = extract_attr(tag, "width").and_then(parse_px)?;
    let height = extract_attr(tag, "height").and_then(parse_px)?;
    (width > 0. && height > 0.).then_some((width, height))
}

fn extract_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=");
    let mut rest = tag;
    while let Some(pos) = rest.find(&needle) {
        let boundary_ok = pos == 0
            || rest.as_bytes()[pos - 1].is_ascii_whitespace()
            || rest.as_bytes()[pos - 1] == b'<';
        rest = &rest[pos + needle.len()..];
        if !boundary_ok {
            continue;
        }
        let quote = rest.chars().next()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let value = &rest[1..];
        let close = value.find(quote)?;
        return Some(&value[..close]);
    }
    None
}

fn parse_px(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let number = trimmed.strip_suffix("px").unwrap_or(trimmed);
    number.parse::<f32>().ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::SvgRenderer;

    use super::{is_closed_fence, render_svg_cached};

    const SAMPLE_FLOWCHART: &str = r#"flowchart LR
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

    #[test]
    fn renders_chinese_flowchart_to_resvg_safe_svg_for_light_and_dark() {
        for dark in [false, true] {
            let direct = super::render_mermaid_svg(SAMPLE_FLOWCHART, dark);
            assert!(direct.is_ok(), "dark={dark} render_svg failed: {direct:?}");
            let rendered =
                render_svg_cached(SAMPLE_FLOWCHART, dark).expect("示例流程图应可渲染为 SVG");
            assert!(rendered.svg.contains("<svg"));
            assert!(!rendered.svg.contains("<foreignObject"));
            assert!(rendered.width > 100. && rendered.height > 100.);

            // 验证 GPUI 内置 SvgRenderer 可正常光栅化该 SVG。
            let image = SvgRenderer::new(Arc::new(()))
                .render_single_frame(rendered.svg.as_bytes(), 2.0)
                .expect("GPUI SvgRenderer 应能光栅化 merman 输出的 SVG");
            let size = image.size(0);
            assert!(size.width.0 > 0 && size.height.0 > 0);
        }
    }

    #[test]
    fn closed_fence_check_guards_streaming_partial_blocks() {
        assert!(!is_closed_fence("```mermaid\nflowchart LR\n  A --> B"));
        assert!(!is_closed_fence("```mermaid"));
        assert!(is_closed_fence("```mermaid\nflowchart LR\n  A --> B\n```"));
        assert!(is_closed_fence(
            "~~~mermaid\nflowchart TD\n  A --> B\n~~~\n"
        ));
    }

    #[test]
    fn invalid_mermaid_returns_none_for_code_block_fallback() {
        assert!(render_svg_cached("not a valid mermaid diagram %%%", false).is_none());
    }

    #[test]
    fn renders_common_mermaid_families_without_foreign_object() {
        let samples = [
            "sequenceDiagram\n    User->>Goldesk: 发送任务\n    Goldesk-->>User: 展示图表",
            "stateDiagram-v2\n    [*] --> Idle\n    Idle --> Running\n    Running --> [*]",
            "classDiagram\n    CoreEngine --> SessionHandle : manages",
            "erDiagram\n    SESSION ||--o{ TURN : contains",
        ];
        for source in samples {
            let rendered = render_svg_cached(source, false).expect("常见图表应可正常渲染");
            assert!(rendered.svg.contains("<svg"), "{source}");
            assert!(!rendered.svg.contains("<foreignObject"), "{source}");
        }
    }
}
