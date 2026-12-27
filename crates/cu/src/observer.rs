//! 观测层：`prism-look` / `prism-read` 的返回体、元素过滤、diff、截图标注与体积预算。

use crate::backend::WindowMeta;
use crate::error::{CuError, CuResult};
use image::{GenericImageView, ImageFormat, Rgba, RgbaImage};
use prism_shared::Element;
use serde_json::{json, Value};
use std::io::Cursor;

/// `prism-look` 默认 / 最大元素数。
pub const LOOK_LIMIT_DEFAULT: usize = 120;
pub const LOOK_LIMIT_MAX: usize = 400;
/// `prism-read` 默认框数。
pub const READ_LIMIT_DEFAULT: usize = 200;
/// 截图长边默认上限与单帧字节上限（沿用 2.0 的 200KB）。
pub const READ_MAX_EDGE_DEFAULT: u32 = 1280;
pub const READ_MAX_BYTES_DEFAULT: usize = 200_000;

pub struct LookInput<'a> {
    pub snapshot_id: &'a str,
    pub at: i64,
    pub elements: &'a [Element],
    pub window: Option<&'a WindowMeta>,
    pub dpi_scale: f64,
    pub backend: &'a str,
    pub filter_role: Option<&'a str>,
    pub filter_name: Option<&'a str>,
    pub limit: usize,
    pub include_offscreen: bool,
    pub diff_from: Option<&'a str>,
    pub past: Option<&'a [Element]>,
}

fn element_json(element: &Element) -> Value {
    json!({
        "ref": element.id,
        "index": element.index,
        "role": element.role,
        "name": element.name,
        "bbox": { "x": element.x, "y": element.y, "w": element.w, "h": element.h },
        "enabled": element.enabled,
        "focused": element.focused,
        "hovered": false,
        "valuePreview": element.value.as_ref().map(|v| v.chars().take(80).collect::<String>()),
    })
}

fn window_json(window: Option<&WindowMeta>, dpi_scale: f64) -> Value {
    match window {
        Some(w) => json!({
            "title": w.title,
            "pid": w.pid,
            "rect": { "x": w.x, "y": w.y, "w": w.w, "h": w.h },
            "dpiScale": dpi_scale,
        }),
        None => json!({ "title": "", "pid": 0, "rect": { "x": 0, "y": 0, "w": 0, "h": 0 }, "dpiScale": dpi_scale }),
    }
}

/// 元素是否在窗口可见区域内。
fn on_screen(element: &Element, window: Option<&WindowMeta>) -> bool {
    if element.w <= 0 || element.h <= 0 {
        return false;
    }
    match window {
        Some(w) if w.w > 0 && w.h > 0 => {
            let overlap_x = element.x + element.w > w.x && element.x < w.x + w.w;
            let overlap_y = element.y + element.h > w.y && element.y < w.y + w.h;
            overlap_x && overlap_y
        }
        _ => true,
    }
}

/// 生成 `prism-look` 回包。
pub fn look_value(input: LookInput<'_>) -> Value {
    let mut visible = 0usize;
    let mut matched: Vec<&Element> = Vec::new();
    for element in input.elements {
        let on = on_screen(element, input.window);
        if on {
            visible += 1;
        }
        if !on && !input.include_offscreen {
            continue;
        }
        if let Some(role) = input.filter_role {
            if !element.role.eq_ignore_ascii_case(role) {
                continue;
            }
        }
        if let Some(name) = input.filter_name {
            if !element.name.contains(name) {
                continue;
            }
        }
        matched.push(element);
    }

    let limit = input.limit.clamp(1, LOOK_LIMIT_MAX);
    let truncated = matched.len() > limit;
    let kept: Vec<Value> = matched
        .iter()
        .take(limit)
        .map(|element| element_json(element))
        .collect();

    let diff = match (input.diff_from, input.past) {
        (Some(from), Some(old)) => json!({
            "from": from,
            "added": added_refs(&kept, old),
            "removed": removed_refs(input.elements, old),
        }),
        _ => Value::Null,
    };

    json!({
        "snapshotId": input.snapshot_id,
        "at": input.at,
        "backend": input.backend,
        "window": window_json(input.window, input.dpi_scale),
        "elements": kept,
        "hiddenCount": input.elements.len().saturating_sub(visible),
        "visibleCount": visible,
        "truncated": truncated,
        "diff": diff,
        "note": if input.elements.is_empty() {
            "该窗口 UIA 没有节点：只能按截图坐标操作，元素语义不可用（no-uia-nodes）"
        } else if truncated {
            "元素超过 limit 被截断，请用 filter / scope 收窄"
        } else {
            ""
        },
    })
}

/// 当前列表里、旧快照中不存在的元素（按 role+name 粗匹配）。
fn added_refs(kept: &[Value], old: &[Element]) -> Vec<String> {
    kept.iter()
        .filter_map(|value| {
            let role = value.get("role")?.as_str()?;
            let name = value.get("name")?.as_str()?;
            let ref_id = value.get("ref")?.as_str()?;
            let exists = old
                .iter()
                .any(|old| old.role == role && old.name == name);
            (!exists).then(|| ref_id.to_string())
        })
        .collect()
}

fn removed_refs(current: &[Element], old: &[Element]) -> Vec<String> {
    old.iter()
        .filter(|old| {
            !current
                .iter()
                .any(|now| now.role == old.role && now.name == old.name)
        })
        .map(|old| old.id.clone())
        .collect()
}

pub struct ReadInput<'a> {
    pub png: &'a [u8],
    pub elements: &'a [Element],
    pub dpi_scale: f64,
    /// 截图覆盖的屏幕物理像素矩形 `(x, y, w, h)`。
    ///
    /// 截图是**窗口裁剪图**，元素坐标却是**屏幕 DIP**。标注必须先用
    /// `(dip * dpiScale - frame.origin)` 换回截图内部坐标，再乘以截图自身的
    /// 降采样比例；否则框会整体偏移（窗口不在屏幕原点时）并在高 DPI /
    /// 大窗口降采样时产生比例误差。
    pub frame: Option<(i32, i32, i32, i32)>,
    pub region: Option<(i32, i32, i32, i32)>,
    pub max_edge: u32,
    pub max_bytes: usize,
    pub annotate: bool,
    pub limit: usize,
}

pub struct ReadImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub cropped: bool,
    pub screen_rect: Option<(i32, i32, i32, i32)>,
}

/// 屏幕 DIP → 截图原始像素的映射。
///
/// 截图可能已经被 capture 层按长边上限降采样，也可能只截了窗口；
/// `scale_x/scale_y` 用解码后的 PNG 尺寸除以窗口物理尺寸得到，不依赖 DPI 假设。
#[derive(Clone, Copy)]
struct ScreenMap {
    dpi: f64,
    origin_x: f64,
    origin_y: f64,
    scale_x: f64,
    scale_y: f64,
}

impl ScreenMap {
    fn new(frame: Option<(i32, i32, i32, i32)>, dpi: f64, image_w: u32, image_h: u32) -> Self {
        match frame {
            Some((x, y, w, h)) if w > 0 && h > 0 => Self {
                dpi,
                origin_x: f64::from(x),
                origin_y: f64::from(y),
                scale_x: f64::from(image_w) / f64::from(w),
                scale_y: f64::from(image_h) / f64::from(h),
            },
            // 没有帧信息时按「整屏截图、原点 0」处理，与旧行为保持一致。
            _ => Self {
                dpi,
                origin_x: 0.0,
                origin_y: 0.0,
                scale_x: 1.0,
                scale_y: 1.0,
            },
        }
    }

    /// 屏幕 DIP 点 → 截图原始像素坐标。
    fn to_px(&self, x: i32, y: i32) -> (f64, f64) {
        (
            (f64::from(x) * self.dpi - self.origin_x) * self.scale_x,
            (f64::from(y) * self.dpi - self.origin_y) * self.scale_y,
        )
    }
}

/// 裁剪 / 降采样 / 标注 / 字节预算。
pub fn render_read(input: &ReadInput<'_>) -> CuResult<ReadImage> {
    let decoded = image::load_from_memory_with_format(input.png, ImageFormat::Png)
        .map_err(|e| CuError::CaptureFailed(format!("截图解码失败：{e}")))?;
    let (full_w, full_h) = decoded.dimensions();
    let screen = ScreenMap::new(input.frame, input.dpi_scale, full_w, full_h);
    let mut image = decoded;

    // region 是对外的屏幕 DIP 坐标；换算到截图原始像素后再裁剪。
    let mut cropped = false;
    let mut crop_origin = (0.0f64, 0.0f64);
    if let Some((x, y, w, h)) = input.region {
        let (fx, fy) = screen.to_px(x, y);
        let fw = f64::from(w) * input.dpi_scale * screen.scale_x;
        let fh = f64::from(h) * input.dpi_scale * screen.scale_y;
        let (px, py) = (fx.round() as i64, fy.round() as i64);
        let (pw, ph) = (fw.round() as u32, fh.round() as u32);
        if px >= 0 && py >= 0 && pw > 0 && ph > 0 && (px as u32) < full_w && (py as u32) < full_h {
            let cw = pw.min(full_w - px as u32).max(1);
            let ch = ph.min(full_h - py as u32).max(1);
            image = image.crop_imm(px as u32, py as u32, cw, ch);
            crop_origin = (px as f64, py as f64);
            cropped = true;
        } else {
            return Err(CuError::RegionOutOfBounds {
                x,
                y,
                w,
                h,
                width: full_w as i32,
                height: full_h as i32,
            });
        }
    }

    // 记录「截图原始像素 → 当前图像像素」的累计缩放，标注时逐级换算。
    let mut fit_x = 1.0f64;
    let mut fit_y = 1.0f64;
    let (w0, h0) = image.dimensions();
    let long_edge = w0.max(h0);
    if long_edge > input.max_edge && input.max_edge > 0 {
        let ratio = f64::from(input.max_edge) / f64::from(long_edge);
        let (nw, nh) = (
            (f64::from(w0) * ratio).round().max(1.0) as u32,
            (f64::from(h0) * ratio).round().max(1.0) as u32,
        );
        image = image.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
        fit_x = f64::from(nw) / f64::from(w0);
        fit_y = f64::from(nh) / f64::from(h0);
    }

    let mut rgba = image.to_rgba8();
    let mut encoded = encode(&rgba)?;
    let mut attempts = 0;
    while encoded.len() > input.max_bytes && attempts < 5 {
        let (w, h) = rgba.dimensions();
        if w <= 64 || h <= 64 {
            break;
        }
        let (nw, nh) = ((w * 3 / 4).max(1), (h * 3 / 4).max(1));
        rgba = image::imageops::resize(
            &rgba,
            nw,
            nh,
            image::imageops::FilterType::Triangle,
        );
        fit_x *= f64::from(nw) / f64::from(w);
        fit_y *= f64::from(nh) / f64::from(h);
        encoded = encode(&rgba)?;
        attempts += 1;
    }
    let mut center_crop = (0.0f64, 0.0f64);
    if encoded.len() > input.max_bytes {
        let (w, h) = rgba.dimensions();
        let (cw, ch) = (w / 2, h / 2);
        rgba = image::imageops::crop_imm(&rgba, w / 4, h / 4, cw, ch).to_image();
        center_crop = (f64::from(w / 4), f64::from(h / 4));
        cropped = true;
    }

    // 所有裁剪 / 降采样完成后再标注，保证框与最终像素一一对应。
    if input.annotate {
        let boxes: Vec<(u32, i32, i32, i32, i32)> = input
            .elements
            .iter()
            .take(input.limit)
            .filter(|e| e.w > 0 && e.h > 0)
            .map(|e| {
                let (ex, ey) = screen.to_px(e.x, e.y);
                (
                    e.index,
                    ((ex - crop_origin.0) * fit_x - center_crop.0).round() as i32,
                    ((ey - crop_origin.1) * fit_y - center_crop.1).round() as i32,
                    (f64::from(e.w) * input.dpi_scale * screen.scale_x * fit_x).round().max(1.0)
                        as i32,
                    (f64::from(e.h) * input.dpi_scale * screen.scale_y * fit_y).round().max(1.0)
                        as i32,
                )
            })
            .collect();
        annotate_boxes(&mut rgba, &boxes);
        encoded = encode(&rgba)?;
    }

    let (width, height) = rgba.dimensions();
    Ok(ReadImage {
        png: encoded,
        width,
        height,
        scale: fit_x,
        cropped,
        screen_rect: input.frame,
    })
}

fn encode(image: &RgbaImage) -> CuResult<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    image
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| CuError::CaptureFailed(format!("PNG 编码失败：{e}")))?;
    Ok(out.into_inner())
}

/// 在图上画框 + 编号（编号与 ref 的 index 一一对应）。
///
/// 坐标是带符号的：窗口外的元素直接跳过，部分露出的元素裁到画面内再画，
/// 避免旧实现用 `max(0)` 把越界框压成贴着图片边缘的长线。
fn annotate_boxes(image: &mut RgbaImage, boxes: &[(u32, i32, i32, i32, i32)]) {
    let stroke = Rgba([255, 196, 0, 255]);
    let (img_w, img_h) = image.dimensions();
    let (max_x, max_y) = (img_w as i32 - 1, img_h as i32 - 1);
    for &(index, x, y, w, h) in boxes {
        if w <= 0 || h <= 0 {
            continue;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(w - 1).min(max_x);
        let y1 = y.saturating_add(h - 1).min(max_y);
        if x0 > x1 || y0 > y1 {
            continue;
        }
        for px in x0..=x1 {
            put(image, px as u32, y0 as u32, stroke);
            put(image, px as u32, y1 as u32, stroke);
        }
        for py in y0..=y1 {
            put(image, x0 as u32, py as u32, stroke);
            put(image, x1 as u32, py as u32, stroke);
        }
        if x0 + 6 <= x1 && y0 + 7 <= y1 {
            draw_number(image, (x0 + 3) as u32, (y0 + 2) as u32, index, stroke);
        }
    }
}

fn put(image: &mut RgbaImage, x: u32, y: u32, color: Rgba<u8>) {
    if x < image.width() && y < image.height() {
        image.put_pixel(x, y, color);
    }
}

/// 3×5 像素字体画数字，避免引入字体库。
fn draw_number(image: &mut RgbaImage, x: u32, y: u32, mut value: u32, color: Rgba<u8>) {
    let mut digits: Vec<u8> = Vec::new();
    if value == 0 {
        digits.push(0);
    }
    while value > 0 {
        digits.push((value % 10) as u8);
        value /= 10;
    }
    digits.reverse();
    let mut cursor = x;
    for digit in digits {
        let glyph = GLYPHS[digit as usize];
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3u32 {
                if bits & (1 << (2 - col)) != 0 {
                    put(image, cursor + col, y + row as u32, color);
                }
            }
        }
        cursor += 4;
    }
}

/// 0–9 的 3×5 位图（每行 3 bit）。
const GLYPHS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

#[cfg(test)]
mod tests {
    use super::*;
    use prism_shared::Element;

    fn element(index: u32, role: &str, name: &str) -> Element {
        Element {
            id: format!("@s1:{index}"),
            index,
            role: role.into(),
            name: name.into(),
            value: None,
            x: 10,
            y: 10,
            w: 100,
            h: 20,
            enabled: true,
            focused: false,
            depth: 1,
        }
    }

    #[test]
    fn look_applies_filter_and_limit() {
        let elements = vec![element(0, "button", "保存"), element(1, "button", "取消"), element(2, "edit", "保存路径")];
        let value = look_value(LookInput {
            snapshot_id: "s1",
            at: 0,
            elements: &elements,
            window: None,
            dpi_scale: 1.0,
            backend: "memory",
            filter_role: Some("button"),
            filter_name: None,
            limit: 1,
            include_offscreen: false,
            diff_from: None,
            past: None,
        });
        assert_eq!(value["elements"].as_array().unwrap().len(), 1);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["visibleCount"], 3);
    }

    #[test]
    fn diff_reports_added_and_removed() {
        let old = vec![element(0, "button", "保存"), element(1, "button", "取消")];
        let now = vec![element(0, "button", "保存"), element(1, "button", "应用")];
        let value = look_value(LookInput {
            snapshot_id: "s2",
            at: 0,
            elements: &now,
            window: None,
            dpi_scale: 1.0,
            backend: "memory",
            filter_role: None,
            filter_name: None,
            limit: 120,
            include_offscreen: false,
            diff_from: Some("s1"),
            past: Some(&old),
        });
        assert_eq!(value["diff"]["added"][0], "@s1:1");
        assert_eq!(value["diff"]["removed"][0], "@s1:1");
    }

    const YELLOW: Rgba<u8> = Rgba([255, 196, 0, 255]);

    fn blank_png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255]));
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, ImageFormat::Png).expect("编码测试图");
        out.into_inner()
    }

    fn at(x: u32, y: u32, w: i32, h: i32) -> Element {
        let mut element = element(0, "button", "目标");
        element.x = x as i32;
        element.y = y as i32;
        element.w = w;
        element.h = h;
        element
    }

    fn annotate(png: &[u8], elements: &[Element], dpi: f64, frame: (i32, i32, i32, i32), region: Option<(i32, i32, i32, i32)>) -> (u32, u32, RgbaImage) {
        let read = render_read(&ReadInput {
            png,
            elements,
            dpi_scale: dpi,
            frame: Some(frame),
            region,
            max_edge: 1_000,
            max_bytes: 10_000_000,
            annotate: true,
            limit: 10,
        })
        .expect("渲染截图");
        let decoded = image::load_from_memory_with_format(&read.png, ImageFormat::Png)
            .expect("解码结果")
            .to_rgba8();
        (read.width, read.height, decoded)
    }

    #[test]
    fn annotation_subtracts_window_origin_instead_of_using_screen_coords() {
        // 截图是窗口裁剪图 (100,50) 起；元素在屏幕 (150,100)。
        let png = blank_png(400, 300);
        let elements = [at(150, 100, 80, 40)];
        let (_, _, image) = annotate(&png, &elements, 1.0, (100, 50, 400, 300), None);
        assert_eq!(image.get_pixel(50, 50), &YELLOW, "左上角必须落在窗口内坐标");
        assert_eq!(image.get_pixel(129, 50), &YELLOW);
        assert_eq!(image.get_pixel(50, 89), &YELLOW);
        // 旧实现会把框画在屏幕坐标 (150,100)，这里必须为空。
        assert_ne!(image.get_pixel(150, 100), &YELLOW);
    }

    #[test]
    fn annotation_tracks_capture_downscale_and_dpi() {
        // 截图 400x300 覆盖屏幕 800x600（capture 侧已降采样 0.5）；
        // 元素是 DIP，DIP 1.25 → 物理坐标要乘 1.25 再减窗口原点、再乘 0.5。
        let png = blank_png(400, 300);
        let elements = [at(200, 120, 80, 40)];
        let (_, _, image) = annotate(&png, &elements, 1.25, (200, 100, 800, 600), None);
        assert_eq!(image.get_pixel(25, 25), &YELLOW);
        assert_eq!(image.get_pixel(74, 49), &YELLOW);
        assert_ne!(image.get_pixel(200, 120), &YELLOW);
    }

    #[test]
    fn annotation_subtracts_region_crop_offset() {
        // 截取屏幕 (150,100,100,100) 区域后，元素相对裁剪图应再减去 (50,50)。
        let png = blank_png(400, 300);
        let elements = [at(160, 110, 20, 20)];
        let (_, _, image) = annotate(
            &png,
            &elements,
            1.0,
            (100, 50, 400, 300),
            Some((150, 100, 100, 100)),
        );
        assert_eq!(image.get_pixel(10, 10), &YELLOW);
        assert_eq!(image.get_pixel(29, 29), &YELLOW);
        assert_ne!(image.get_pixel(60, 60), &YELLOW);
    }
}
