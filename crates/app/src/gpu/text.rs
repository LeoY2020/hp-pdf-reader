//! 文字与图标渲染（glyphon 0.12 + cosmic-text 0.19）。
//!
//! 排版结果按「文本 + 字号 + 字重 + 换行宽度 + 图标标记 + 省略号」缓存，
//! 同一段文字只在首次出现时进行 shaping，之后每帧只做 GPU 侧的 prepare。

use std::collections::HashMap;

use glyphon::cosmic_text::{Ellipsize, EllipsizeHeightLimit, Wrap};
use glyphon::{
    Attrs, Buffer, Cache, Color as TextColor, Family, FontSystem, Metrics, Resolution, Shaping,
    SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport, Weight,
};

use super::renderer::{Align, Rect};

/// 文本缓存上限，超出后整体清空（临时 UI 场景足够）。
const MAX_CACHED_TEXTS: usize = 512;

/// 缓存键。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TextKey {
    text: String,
    px_bits: u32,
    weight: u16,
    width_bits: u32,
    ellipsis: bool,
    icon: bool,
}

impl TextKey {
    fn new(text: &str, px: f32, weight: u16, width: f32, ellipsis: bool, icon: bool) -> Self {
        Self {
            text: text.to_owned(),
            px_bits: px.to_bits(),
            weight,
            width_bits: width.to_bits(),
            ellipsis,
            icon,
        }
    }
}

/// 一次绘制请求。
struct TextDraw {
    key: TextKey,
    rect: Rect,
    color: TextColor,
    align: Align,
}

/// 缓存的排版结果。
struct TextEntry {
    buffer: Buffer,
    /// 文本实际宽度（物理像素）
    width: f32,
    /// 文本实际高度（物理像素）
    height: f32,
}

/// 文字渲染系统。
pub struct TextSystem {
    font_system: FontSystem,
    swash_cache: SwashCache,
    /// glyphon 的缓存对象，需要与 Viewport / TextAtlas 同寿命。
    _cache: Cache,
    viewport: Viewport,
    atlas: TextAtlas,
    renderer: TextRenderer,
    entries: HashMap<TextKey, TextEntry>,
    draws: Vec<TextDraw>,
    ui_family: String,
    icon_family: Option<String>,
}

impl TextSystem {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let font_system = FontSystem::new();

        // 字体族优先级：Segoe UI Variable → Segoe UI → 微软雅黑 UI。
        let ui_candidates = [
            "Segoe UI Variable Text",
            "Segoe UI Variable Display",
            "Segoe UI",
            "Microsoft YaHei UI",
        ];
        let ui_family = ui_candidates
            .iter()
            .find(|candidate| family_exists(&font_system, candidate))
            .map(|name| (*name).to_owned())
            .unwrap_or_else(|| "Segoe UI".to_owned());

        // 图标字体：Segoe Fluent Icons → Segoe MDL2 Assets。
        let icon_candidates = ["Segoe Fluent Icons", "Segoe MDL2 Assets"];
        let icon_family = icon_candidates
            .iter()
            .find(|candidate| family_exists(&font_system, candidate))
            .map(|name| (*name).to_owned());

        log::info!(
            "字体：正文 = {ui_family}，图标 = {}",
            icon_family.as_deref().unwrap_or("<无>")
        );

        let cache = Cache::new(device);
        let viewport = Viewport::new(device, &cache);
        let mut atlas = TextAtlas::new(device, queue, &cache, format);
        let renderer =
            TextRenderer::new(&mut atlas, device, wgpu::MultisampleState::default(), None);

        Self {
            font_system,
            swash_cache: SwashCache::new(),
            _cache: cache,
            viewport,
            atlas,
            renderer,
            entries: HashMap::new(),
            draws: Vec::new(),
            ui_family,
            icon_family,
        }
    }

    /// 正文所属字体族（供后续控件复用）。
    #[allow(dead_code)]
    pub fn ui_family(&self) -> &str {
        &self.ui_family
    }

    /// 字体预热：启动时先对常用界面文字做一次 shaping。
    ///
    /// cosmic-text 的 shaping 结果按「文本 + 字重 + 字号」缓存，首次出现的文字若在
    /// 首帧才排版会明显拖慢首屏；这里提前把命令栏 / 状态栏 / 设置面板的文案过一遍。
    /// 排版结果不保留（键里含宽度，实际绘制时宽度不同），预热的是字体库与字形缓存。
    pub fn warm_up(&mut self, scale: f32) {
        const TEXTS: [&str; 24] = [
            "HP PDF Reader",
            "搜索 Ctrl+F",
            "打开 PDF",
            "打开 PDF 文件开始阅读",
            "侧栏",
            "上一页",
            "下一页",
            "缩小",
            "放大",
            "适应宽度",
            "适应页面",
            "设置",
            "颜色模式",
            "渲染方式",
            "跟随系统",
            "浅色",
            "深色",
            "自动",
            "自然滚动（内容跟随手指）",
            "平滑滚动",
            "预渲染首屏与相邻页",
            "1 / 1",
            "100%",
            "已复制",
        ];
        let scale = scale.max(0.5);
        for px in [14.0_f32 * scale, 12.0 * scale] {
            for text in TEXTS {
                let key = TextKey::new(text, px, 400, 400.0 * scale, true, false);
                let _ = build_entry(&mut self.font_system, &key, &self.ui_family);
            }
        }
        log::debug!("字体预热完成（{} 段文案）", TEXTS.len() * 2);
    }

    pub fn begin(&mut self) {
        self.draws.clear();
    }

    /// 绘制一段文字。`rect` 为物理像素；`px` 已包含 DPI 缩放。
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        text: &str,
        rect: Rect,
        px: f32,
        weight: u16,
        color: TextColor,
        align: Align,
        ellipsis: bool,
    ) {
        if text.is_empty() || rect.w <= 0.5 || rect.h <= 0.5 {
            return;
        }
        let width = rect.w;
        self.draws.push(TextDraw {
            key: TextKey::new(text, px, weight, width, ellipsis, false),
            rect,
            color,
            align,
        });
    }

    /// 绘制一个图标字形（如 `\u{E8A5}`），使用 Fluent 图标字体。
    pub fn draw_icon(&mut self, glyph: char, rect: Rect, px: f32, color: TextColor) {
        if self.icon_family.is_none() {
            return;
        }
        let mut text = String::new();
        text.push(glyph);
        self.draws.push(TextDraw {
            key: TextKey::new(&text, px, 400, rect.w.max(px), false, true),
            rect,
            color,
            align: Align::Center,
        });
    }

    /// 丢弃排版缓存（DPI 变化后调用）。
    pub fn clear_cache(&mut self) {
        self.entries.clear();
    }

    /// 上传排版结果与图集，必须在开始 render pass 之前调用。
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: (u32, u32),
    ) -> Result<(), glyphon::PrepareError> {
        let resolution = Resolution {
            width: size.0.max(1),
            height: size.1.max(1),
        };
        self.viewport.update(queue, resolution);
        if self.draws.is_empty() {
            return Ok(());
        }

        let Self {
            font_system,
            swash_cache,
            viewport,
            atlas,
            renderer,
            entries,
            draws,
            ui_family,
            icon_family,
            ..
        } = self;

        if entries.len() > MAX_CACHED_TEXTS {
            entries.clear();
        }

        for draw in draws.iter() {
            if entries.contains_key(&draw.key) {
                continue;
            }
            let family = if draw.key.icon {
                icon_family.as_deref().unwrap_or(ui_family.as_str())
            } else {
                ui_family.as_str()
            };
            let entry = build_entry(&mut *font_system, &draw.key, family);
            entries.insert(draw.key.clone(), entry);
        }

        let mut areas = Vec::with_capacity(draws.len());
        for draw in draws.iter() {
            let Some(entry) = entries.get(&draw.key) else {
                continue;
            };
            let left = match draw.align {
                Align::Left => draw.rect.x,
                Align::Center => draw.rect.x + (draw.rect.w - entry.width) * 0.5,
                Align::Right => draw.rect.x + draw.rect.w - entry.width,
            };
            // 垂直居中；文本高于盒子时回退到顶部对齐。
            let top = draw
                .rect
                .y
                .max(draw.rect.y + (draw.rect.h - entry.height) * 0.5);
            // 裁剪框按「盒子」与「实际字形范围」的并集再放宽 6px：
            // 行高（line_height）通常小于 ascent+descent，只用盒子会让贴边的文字被切掉底部。
            let text_bottom = top + entry.height + 6.0;
            let bounds = TextBounds {
                left: draw.rect.x.floor() as i32 - 1,
                top: draw.rect.y.floor() as i32 - 6,
                right: (draw.rect.x + draw.rect.w).ceil() as i32 + 1,
                bottom: (draw.rect.y + draw.rect.h).max(text_bottom).ceil() as i32 + 6,
            };
            areas.push(TextArea {
                buffer: &entry.buffer,
                left: left.round(),
                top: top.round(),
                scale: 1.0,
                bounds,
                default_color: draw.color,
                custom_glyphs: &[],
            });
        }

        renderer.prepare(
            device,
            queue,
            &mut *font_system,
            atlas,
            viewport,
            areas,
            swash_cache,
        )?;
        atlas.trim();
        Ok(())
    }

    /// 在给定的 render pass 内绘制文字。
    pub fn render(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let Err(err) = self.renderer.render(&self.atlas, &self.viewport, pass) {
            log::warn!("glyphon 渲染失败: {err}");
        }
    }
}

/// 在系统字体库中查找字体族是否存在。
fn family_exists(font_system: &FontSystem, family: &str) -> bool {
    font_system
        .db()
        .faces()
        .any(|face| face.families.iter().any(|(name, _)| name == family))
}

/// 构造并排版一个文本缓冲区。
fn build_entry(font_system: &mut FontSystem, key: &TextKey, family: &str) -> TextEntry {
    let px = f32::from_bits(key.px_bits);
    let line_height = (px * 1.32).ceil();
    let metrics = Metrics::new(px, line_height);
    let mut buffer = Buffer::new(font_system, metrics);
    let width = f32::from_bits(key.width_bits).max(1.0);
    buffer.set_size(Some(width), None);
    if key.icon {
        buffer.set_wrap(Wrap::None);
    } else {
        buffer.set_wrap(Wrap::WordOrGlyph);
        if key.ellipsis {
            buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
        }
    }

    let attrs = Attrs::new()
        .family(Family::Name(family))
        .weight(Weight(key.weight));
    buffer.set_text(&key.text, &attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(font_system, false);

    let mut width_px: f32 = 0.0;
    let mut height_px: f32 = 0.0;
    for run in buffer.layout_runs() {
        width_px = width_px.max(run.line_w);
        height_px = height_px.max(run.line_top + run.line_height);
    }
    TextEntry {
        buffer,
        width: width_px,
        height: height_px,
    }
}
