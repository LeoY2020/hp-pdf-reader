//! 用户设置：颜色模式、渲染方式、滚动与性能选项。
//!
//! 持久化到 `%APPDATA%\HpPdfReader\settings.json`，写入采用「临时文件 + rename」，
//! 解析对缺失字段、未知字段、非法取值全部容错（回退默认值），
//! 保证设置文件被改坏时程序仍能正常启动。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// 设置目录名（与窗口状态共用）。
const DIR: &str = "HpPdfReader";
/// 设置文件名。
const FILE: &str = "settings.json";

/// 颜色模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    /// 跟随系统（监听系统主题切换）。
    System,
    Light,
    Dark,
}

impl ColorMode {
    /// 面板上的排列顺序。
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    /// 序列化用的键。
    fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == text)
    }

    /// 当前应使用深色还是浅色主题。
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark => true,
        }
    }

    /// 面板上的序号。
    pub fn index(self) -> usize {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::System)
    }
}

/// 渲染方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    /// 自动：优先独立显卡 / 集成显卡。
    Auto,
    /// 强制 GPU 适配器。
    Gpu,
    /// 强制 CPU 软件光栅化（wgpu 的 WARP / lavapipe 回退适配器）。
    Cpu,
}

impl RenderMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Gpu, Self::Cpu];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Gpu => "GPU",
            Self::Cpu => "CPU",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == text)
    }

    /// 是否要求软件适配器（CPU 渲染）。
    pub fn prefers_software(self) -> bool {
        matches!(self, Self::Cpu)
    }

    pub fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::Gpu => 1,
            Self::Cpu => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::Auto)
    }
}

/// 全部用户设置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// 颜色模式。
    pub color_mode: ColorMode,
    /// 渲染方式。
    pub render_mode: RenderMode,
    /// 自然滚动：开启后滚动方向反转（触控板「内容跟随手指」）。
    pub natural_scroll: bool,
    /// 平滑滚动：滚轮滚动带缓动，关闭后立即落位。
    pub smooth_scroll: bool,
    /// 预渲染：打开文档即请求首屏与相邻页，并扩大预取范围。
    pub prerender: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            color_mode: ColorMode::System,
            render_mode: RenderMode::Auto,
            natural_scroll: false,
            smooth_scroll: true,
            prerender: true,
        }
    }
}

impl Settings {
    /// 序列化为一行 JSON。
    pub fn format(&self) -> String {
        format!(
            "{{\"color_mode\":\"{}\",\"render_mode\":\"{}\",\"natural_scroll\":{},\"smooth_scroll\":{},\"prerender\":{}}}",
            self.color_mode.key(),
            self.render_mode.key(),
            self.natural_scroll,
            self.smooth_scroll,
            self.prerender
        )
    }

    /// 解析 `format` 的输出：合法字段覆盖默认值，其余保持默认。
    pub fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        if let Some(mode) = string_field(text, "color_mode").and_then(|v| ColorMode::parse(&v)) {
            settings.color_mode = mode;
        }
        if let Some(mode) = string_field(text, "render_mode").and_then(|v| RenderMode::parse(&v)) {
            settings.render_mode = mode;
        }
        if let Some(value) = bool_field(text, "natural_scroll") {
            settings.natural_scroll = value;
        }
        if let Some(value) = bool_field(text, "smooth_scroll") {
            settings.smooth_scroll = value;
        }
        if let Some(value) = bool_field(text, "prerender") {
            settings.prerender = value;
        }
        settings
    }
}

/// 设置文件路径（`%APPDATA%` 不可用时返回 `None`）。
pub fn path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join(DIR).join(FILE))
}

/// 读取设置；文件缺失或损坏时返回默认值。
pub fn load() -> Settings {
    let Some(path) = path() else {
        return Settings::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let settings = Settings::parse(&text);
            log::info!("已加载设置：{}", settings.format());
            settings
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(err) => {
            log::warn!("读取设置失败（使用默认值）：{err}");
            Settings::default()
        }
    }
}

/// 保存设置（原子写入：先写临时文件再 rename，避免断电留下半个文件）。
pub fn save(settings: &Settings) -> Result<()> {
    let path = path().context("无法确定设置文件位置（%APPDATA% 不可用）")?;
    write_atomic(&path, &settings.format())
        .with_context(|| format!("写入设置失败：{}", path.display()))?;
    Ok(())
}

/// 原子写入：同目录临时文件 + rename。
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    // Windows 上 rename 会覆盖已存在的目标文件。
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            // 极少见（目标被占用）：清理临时文件，避免残留。
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// 取 `"key":"value"` 的字符串值。
fn string_field(text: &str, key: &str) -> Option<String> {
    let rest = value_after_key(text, key)?;
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// 取 `"key":true/false` 的布尔值。
fn bool_field(text: &str, key: &str) -> Option<bool> {
    let rest = value_after_key(text, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// 定位 `"key"` 之后冒号右侧（已去掉前导空白）。
fn value_after_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let start = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = &text[start..];
    let colon = rest.find(':')? + 1;
    Some(rest[colon..].trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let settings = Settings {
            color_mode: ColorMode::Dark,
            render_mode: RenderMode::Cpu,
            natural_scroll: true,
            smooth_scroll: false,
            prerender: false,
        };
        assert_eq!(Settings::parse(&settings.format()), settings);
        // 默认值也能往返
        assert_eq!(
            Settings::parse(&Settings::default().format()),
            Settings::default()
        );
    }

    #[test]
    fn empty_or_partial_file_uses_defaults() {
        assert_eq!(Settings::parse(""), Settings::default());
        assert_eq!(Settings::parse("{}"), Settings::default());
        let partial = "{\"smooth_scroll\":false}";
        let parsed = Settings::parse(partial);
        assert!(!parsed.smooth_scroll);
        assert_eq!(parsed.color_mode, Settings::default().color_mode);
        // 字段顺序无关、空白可忽略
        let shuffled = "{ \"render_mode\" : \"gpu\" , \"color_mode\" : \"light\" }";
        let parsed = Settings::parse(shuffled);
        assert_eq!(parsed.render_mode, RenderMode::Gpu);
        assert_eq!(parsed.color_mode, ColorMode::Light);
    }

    #[test]
    fn invalid_values_fall_back_to_defaults() {
        let text = "{\"color_mode\":\"purple\",\"render_mode\":42,\"natural_scroll\":\"yes\"}";
        assert_eq!(Settings::parse(text), Settings::default());
        // 未知字段被忽略
        let text = "{\"mystery\":123,\"color_mode\":\"dark\"}";
        assert_eq!(Settings::parse(text).color_mode, ColorMode::Dark);
    }

    #[test]
    fn color_mode_resolves_system_theme() {
        assert!(ColorMode::System.is_dark(true));
        assert!(!ColorMode::System.is_dark(false));
        assert!(!ColorMode::Light.is_dark(true));
        assert!(ColorMode::Dark.is_dark(false));
        // 索引往返
        for mode in ColorMode::ALL {
            assert_eq!(ColorMode::from_index(mode.index()), mode);
        }
        for mode in RenderMode::ALL {
            assert_eq!(RenderMode::from_index(mode.index()), mode);
        }
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("hp-pdf-settings-{}", std::process::id()));
        let path = dir.join("settings.json");
        write_atomic(&path, "first").expect("首次写入");
        write_atomic(&path, "second").expect("覆盖写入");
        assert_eq!(std::fs::read_to_string(&path).expect("读取"), "second");
        // 临时文件不残留
        assert!(!path.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
