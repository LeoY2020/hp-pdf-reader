//! Fluent 设计令牌。
//!
//! 所有尺寸单位为 DIP（设备无关像素），渲染时统一乘以窗口 `scale_factor`。
//! 颜色使用 `#AARRGGBB` 书写习惯（与 WinUI / XAML 一致）。
//!
//! 这里刻意提供**完整**的令牌集合（明暗两套、全部字号与间距），
//! 当前自检界面只消费了其中一部分，其余留给后续阅读器 UI 复用。
#![allow(dead_code)]

use glyphon::Color as GlyphonColor;

/// 直通 sRGB（非线性）颜色，带 alpha。
///
/// 渲染前需要转成线性空间（见 [`Color::linear`]），因为表面格式是 `*UnormSrgb`：
/// GPU 会把着色器输出的线性值编码成 sRGB 存储，所以 CPU 侧必须先把 sRGB 反编码成线性。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);
    pub const WHITE: Self = Self::new(255, 255, 255, 255);
    pub const BLACK: Self = Self::new(0, 0, 0, 255);

    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// 由 `0xAARRGGBB` 构造。
    pub const fn from_argb(v: u32) -> Self {
        Self {
            r: ((v >> 16) & 0xFF) as u8,
            g: ((v >> 8) & 0xFF) as u8,
            b: (v & 0xFF) as u8,
            a: ((v >> 24) & 0xFF) as u8,
        }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// 线性空间 RGBA，供 wgpu 着色器直接使用。
    pub fn linear(self) -> [f32; 4] {
        [
            srgb_to_linear(self.r),
            srgb_to_linear(self.g),
            srgb_to_linear(self.b),
            self.a as f32 / 255.0,
        ]
    }

    /// 交给 glyphon / cosmic-text 的颜色（其内部自行做 sRGB 处理）。
    pub fn to_glyphon(self) -> GlyphonColor {
        GlyphonColor::rgba(self.r, self.g, self.b, self.a)
    }

    /// 不透明版本。
    pub const fn opaque(self) -> Self {
        self.with_alpha(255)
    }
}

fn srgb_to_linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// 圆角半径令牌。
#[derive(Clone, Copy, Debug)]
pub struct Radii {
    pub small: f32,
    pub medium: f32,
}

/// 字号令牌。
#[derive(Clone, Copy, Debug)]
pub struct FontSizes {
    pub caption: f32,
    pub body: f32,
    pub subtitle: f32,
    pub title: f32,
}

/// 间距令牌。
#[derive(Clone, Copy, Debug)]
pub struct Spacing {
    pub xs: f32,
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
}

/// 一套完整主题（明 / 暗）。
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    /// 窗口底色。Win11 上是 Mica 的近似底色；Win10 或 Mica 不可用时作为不透明回退。
    pub background: Color,
    /// 卡片 / 面板底色（Mica 之上的图层）。
    pub layer: Color,
    /// 次级面板（命令栏等）。
    pub layer_alt: Color,
    /// 描边。
    pub stroke: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    /// 系统强调色（取自 DWM，缺省 #0067C0）。
    pub accent: Color,
    pub control_hover: Color,
    pub control_pressed: Color,
    /// 输入框 / 分段控件轨道底色。
    pub field: Color,
    /// 设置卡片底色（WinUI `CardBackground`）。
    pub card: Color,
    /// 悬浮提示底色。
    pub tooltip_bg: Color,
    /// 悬浮提示描边。
    pub tooltip_border: Color,
    /// 悬浮提示文字。
    pub tooltip_text: Color,
    /// 阴影颜色。
    pub shadow: Color,
    pub radii: Radii,
    pub fonts: FontSizes,
    pub space: Spacing,
}

impl Theme {
    /// 浅色主题（本版使用）。
    pub fn light() -> Self {
        Self {
            dark: false,
            background: Color::from_argb(0xFFF3F3F3),
            layer: Color::from_argb(0xF9FF_FFFF),
            layer_alt: Color::from_argb(0xE6FF_FFFF),
            stroke: Color::from_argb(0x0F00_0000),
            text_primary: Color::from_argb(0xE400_0000),
            text_secondary: Color::from_argb(0x9E00_0000),
            accent: Color::from_argb(0xFF00_67C0),
            control_hover: Color::from_argb(0x0A00_0000),
            control_pressed: Color::from_argb(0x0600_0000),
            field: Color::from_argb(0xFFFF_FFFF),
            card: Color::from_argb(0xB3FF_FFFF),
            tooltip_bg: Color::from_argb(0xF2F9_F9F9),
            tooltip_border: Color::from_argb(0x0F00_0000),
            tooltip_text: Color::from_argb(0xE400_0000),
            shadow: Color::from_argb(0x1F00_0000),
            radii: Radii {
                small: 4.0,
                medium: 8.0,
            },
            fonts: FontSizes {
                caption: 12.0,
                body: 14.0,
                subtitle: 16.0,
                title: 20.0,
            },
            space: Spacing {
                xs: 4.0,
                sm: 8.0,
                md: 12.0,
                lg: 16.0,
            },
        }
    }

    /// 深色主题（Win11 深色 Fluent 近似值）。
    pub fn dark() -> Self {
        Self {
            dark: true,
            background: Color::from_argb(0xFF20_2020),
            layer: Color::from_argb(0xF92B_2B2B),
            layer_alt: Color::from_argb(0xE62C_2C2C),
            stroke: Color::from_argb(0x0FFF_FFFF),
            text_primary: Color::from_argb(0xE4FF_FFFF),
            text_secondary: Color::from_argb(0x9EFF_FFFF),
            accent: Color::from_argb(0xFF60_CDFF),
            control_hover: Color::from_argb(0x0FFF_FFFF),
            control_pressed: Color::from_argb(0x06FF_FFFF),
            field: Color::from_argb(0xFF32_3232),
            card: Color::from_argb(0x0DFF_FFFF),
            tooltip_bg: Color::from_argb(0xF22C_2C2C),
            tooltip_border: Color::from_argb(0x0FFF_FFFF),
            tooltip_text: Color::from_argb(0xE4FF_FFFF),
            shadow: Color::from_argb(0x6600_0000),
            ..Self::light()
        }
    }

    /// 按明暗标志取主题。
    pub fn by_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// 用系统强调色替换默认强调色。
    pub fn with_accent(mut self, accent: Color) -> Self {
        self.accent = accent.opaque();
        self
    }
}
