//! 引擎冒烟测试：用手写的最小 PDF 验证文档打开、页面尺寸与位图渲染。
//!
//! 本机（或 CI）缺少 PDFium 动态库时，测试只打印提示并提前返回，不视为失败。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pdfcore::{Engine, Event};

/// 手写一页 PDF：页面 612x792 pt，内容为一个黑色方块（保证渲染结果不是全白）。
fn minimal_pdf() -> Vec<u8> {
    let content = b"0 0 0 rg\n100 100 200 200 re f\n";

    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> /Contents 4 0 R >>"
            .to_vec(),
    ];

    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"endstream");
    objects.push(stream);

    let mut pdf = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());

    for (index, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }

    let xref_offset = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");

    for offset in &offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }

    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );

    pdf
}

/// PDFium 动态库在各平台上的文件名。
fn library_file_name() -> &'static str {
    if cfg!(windows) {
        "pdfium.dll"
    } else if cfg!(target_os = "macos") {
        "libpdfium.dylib"
    } else {
        "libpdfium.so"
    }
}

/// 尝试定位 PDFium 动态库目录，并写入 `PDFIUM_DYNAMIC_LIB_PATH`。
///
/// 返回 `false` 表示本机没有动态库，调用方应跳过测试。
fn prepare_pdfium() -> bool {
    if std::env::var_os("PDFIUM_DYNAMIC_LIB_PATH").is_some() {
        return true;
    }

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));

    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(workspace_root) = manifest.parent().and_then(|path| path.parent()) {
        candidates.push(workspace_root.to_path_buf());
        candidates.push(workspace_root.join("target").join("debug"));
        candidates.push(workspace_root.join("target").join("release"));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
        }
    }

    for dir in candidates {
        if dir.join(library_file_name()).is_file() {
            std::env::set_var("PDFIUM_DYNAMIC_LIB_PATH", &dir);
            return true;
        }
    }

    false
}

/// 阻塞等待某页的渲染事件（测试专用）。
fn wait_for_page(engine: &Engine, page: usize) -> (u32, u32, Vec<u8>) {
    let deadline = Instant::now() + Duration::from_secs(20);

    loop {
        while let Some(event) = engine.try_recv() {
            match event {
                Event::PageRendered {
                    page: rendered_page,
                    width,
                    height,
                    bgra,
                } if rendered_page == page => return (width, height, bgra),
                Event::Failed {
                    page: failed_page,
                    message,
                } => panic!("渲染失败（page={failed_page:?}）: {message}"),
                _ => {}
            }
        }

        assert!(Instant::now() < deadline, "等待第 {page} 页渲染事件超时");

        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn engine_opens_and_renders_minimal_pdf() {
    if !prepare_pdfium() {
        println!(
            "跳过：未找到 {}，无法测试 PDFium 渲染路径",
            library_file_name()
        );
        return;
    }

    let bytes = Arc::new(minimal_pdf());

    let (engine, info) = match Engine::open(bytes, 2) {
        Ok(engine) => engine,
        Err(pdfcore::PdfError::PdfiumUnavailable(message)) => {
            println!("跳过：PDFium 不可用（{message}）");
            return;
        }
        Err(err) => panic!("打开文档失败: {err}"),
    };

    assert_eq!(engine.page_count(), 1);
    assert_eq!(info.pages.len(), 1);

    let size = engine.page_size(0).expect("第 0 页尺寸缺失");
    assert!(
        (size.width - 612.0).abs() < 1.0,
        "页面宽度异常: {}",
        size.width
    );
    assert!(
        (size.height - 792.0).abs() < 1.0,
        "页面高度异常: {}",
        size.height
    );

    let epoch = engine.bump_epoch();
    engine.request_page(0, 612, 792, epoch);

    let (width, height, bgra) = wait_for_page(&engine, 0);
    assert_eq!((width, height), (612, 792));
    assert_eq!(bgra.len(), 612 * 792 * 4);

    // 黑色方块面积约 200x200 像素，远大于阈值，确保不是全白或全透明。
    let non_white = count_non_white_pixels(&bgra);

    assert!(
        non_white > 10_000,
        "渲染结果疑似全白，非白像素数 = {non_white}"
    );

    // 方块在 PDF 坐标 (100..300, 100..300)，换算成左上原点后落在 y≈492..692。
    let inside = pixel_at(&bgra, width, 150, 600);
    assert!(
        inside[0] < 40 && inside[1] < 40 && inside[2] < 40,
        "方块内像素不是黑色: {inside:?}"
    );
    assert_eq!(inside[3], 255, "位图应完全不透明");

    let outside = pixel_at(&bgra, width, 20, 20);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "页面空白处应为白色: {outside:?}"
    );
}

/// 取 (x, y) 处的 BGRA 像素（左上原点）。
fn pixel_at(bgra: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let offset = ((y * width + x) * 4) as usize;

    [
        bgra[offset],
        bgra[offset + 1],
        bgra[offset + 2],
        bgra[offset + 3],
    ]
}

/// 统计非白像素数量（BGRA8，逐像素检查颜色通道）。
fn count_non_white_pixels(bgra: &[u8]) -> usize {
    let mut count = 0;
    let mut index = 0;

    while index + 3 < bgra.len() {
        if bgra[index] < 200 || bgra[index + 1] < 200 || bgra[index + 2] < 200 {
            count += 1;
        }

        index += 4;
    }

    count
}

#[test]
fn engine_renders_thumbnail_with_page_aspect_ratio() {
    if !prepare_pdfium() {
        println!("跳过：未找到 {}，无法测试缩略图渲染", library_file_name());
        return;
    }

    let bytes = Arc::new(minimal_pdf());

    let (engine, _info) = match Engine::open(bytes, 1) {
        Ok(engine) => engine,
        Err(pdfcore::PdfError::PdfiumUnavailable(message)) => {
            println!("跳过：PDFium 不可用（{message}）");
            return;
        }
        Err(err) => panic!("打开文档失败: {err}"),
    };

    let epoch = engine.bump_epoch();
    engine.request_thumb(0, 204, epoch);

    let deadline = Instant::now() + Duration::from_secs(20);

    loop {
        while let Some(event) = engine.try_recv() {
            match event {
                Event::ThumbRendered {
                    page,
                    width,
                    height,
                    bgra,
                } => {
                    assert_eq!(page, 0);
                    assert_eq!(width, 204);
                    // 612x792 的页面按宽度 204 缩放后高度应为 264。
                    assert_eq!(height, 264);
                    assert_eq!(bgra.len(), (width * height * 4) as usize);
                    return;
                }
                Event::Failed { message, .. } => panic!("缩略图渲染失败: {message}"),
                _ => {}
            }
        }

        assert!(Instant::now() < deadline, "等待缩略图事件超时");

        std::thread::sleep(Duration::from_millis(10));
    }
}
