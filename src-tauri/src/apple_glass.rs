//! Apple 玻璃背景：只捕获 Windows 专用壁纸层，不读取整屏合成结果。
//! 捕获与图像烘焙均在工作线程执行；任何失败都由调用方回退到系统亚克力。

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use std::{ffi::c_void, io::Cursor, mem::size_of, path::PathBuf};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT},
    Graphics::Gdi::{
        ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HDC,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetClientRect, GetSystemMetrics,
        GetWindowRect, SystemParametersInfoW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETDESKWALLPAPER,
    },
};

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: HWND, hdc: HDC, flags: u32) -> i32;
}

const PW_RENDERFULLCONTENT: u32 = 0x2;

#[derive(Clone, Copy)]
struct NativeRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl NativeRect {
    fn width(self) -> i32 { self.right - self.left }
    fn height(self) -> i32 { self.bottom - self.top }

    fn contains(self, other: Self) -> bool {
        other.left >= self.left && other.top >= self.top
            && other.right <= self.right && other.bottom <= self.bottom
    }
}

impl From<RECT> for NativeRect {
    fn from(r: RECT) -> Self {
        Self { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

/// 捕获窗口客户区对应的壁纸并返回烘焙后的 PNG base64。
pub fn capture_base64(hwnd: isize, blur: i32) -> Option<String> {
    let target = client_rect_screen(hwnd as HWND)?;
    if target.width() < 32 || target.height() < 32
        || target.width() > 8192 || target.height() > 8192
    {
        return None;
    }
    // 专用壁纸 WorkerW 失败或锁屏黑帧时只回退壁纸文件，绝不截取包含应用窗口的屏幕。
    let source = capture_wallpaper_layer(target)
        .filter(|image| !is_near_black(image))
        .or_else(|| render_wallpaper_file(target))?;
    let baked = bake(source, blur.clamp(8, 64));
    let mut png = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(baked).write_to(&mut png, ImageFormat::Png).ok()?;
    Some(B64.encode(png.into_inner()))
}

fn is_near_black(image: &RgbaImage) -> bool {
    // 8×8 均匀采样；避免锁屏或显示器关闭时把全黑帧贴成有效背景。
    for y in 0..8 {
        for x in 0..8 {
            let pixel = image.get_pixel(
                (image.width() - 1) * x / 7,
                (image.height() - 1) * y / 7,
            );
            if pixel[0] >= 4 || pixel[1] >= 4 || pixel[2] >= 4 { return false; }
        }
    }
    true
}

fn client_rect_screen(hwnd: HWND) -> Option<NativeRect> {
    unsafe {
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetClientRect(hwnd, &mut rect) == 0 { return None; }
        let mut origin = POINT { x: rect.left, y: rect.top };
        if ClientToScreen(hwnd, &mut origin) == 0 { return None; }
        Some(NativeRect {
            left: origin.x,
            top: origin.y,
            right: origin.x + rect.right - rect.left,
            bottom: origin.y + rect.bottom - rect.top,
        })
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn find_defview_host(hwnd: HWND, data: LPARAM) -> i32 {
    let class = wide("WorkerW");
    let defview = wide("SHELLDLL_DefView");
    let mut name = [0u16; 64];
    let len = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32);
    if len > 0
        && name[..len as usize] == class[..class.len() - 1]
        && !FindWindowExW(hwnd, std::ptr::null_mut(), defview.as_ptr(), std::ptr::null()).is_null()
    {
        *(data as *mut HWND) = hwnd;
        return 0;
    }
    1
}

fn wallpaper_worker() -> Option<HWND> {
    unsafe {
        let progman = wide("Progman");
        if FindWindowW(progman.as_ptr(), std::ptr::null()).is_null() { return None; }
        let mut defview_host: HWND = std::ptr::null_mut();
        EnumWindows(Some(find_defview_host), &mut defview_host as *mut HWND as LPARAM);
        if defview_host.is_null() { return None; }
        let worker = wide("WorkerW");
        let hwnd = FindWindowExW(
            std::ptr::null_mut(), defview_host, worker.as_ptr(), std::ptr::null(),
        );
        (!hwnd.is_null()).then_some(hwnd)
    }
}

fn capture_wallpaper_layer(target: NativeRect) -> Option<RgbaImage> {
    unsafe {
        let worker = wallpaper_worker()?;
        let mut raw = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetWindowRect(worker, &mut raw) == 0 { return None; }
        let wall = NativeRect::from(raw);
        if !wall.contains(target) || wall.width() <= 0 || wall.height() <= 0
            || wall.width() > 16384 || wall.height() > 16384
        {
            return None;
        }
        print_window(worker, wall, target)
    }
}

/// PrintWindow 只打印专用壁纸 WorkerW；随后按物理像素裁出客户区。
unsafe fn print_window(hwnd: HWND, wall: NativeRect, target: NativeRect) -> Option<RgbaImage> {
    let screen = GetDC(std::ptr::null_mut());
    if screen.is_null() { return None; }
    let dc = CreateCompatibleDC(screen);
    let bitmap = if dc.is_null() {
        std::ptr::null_mut()
    } else {
        CreateCompatibleBitmap(screen, wall.width(), wall.height())
    };
    ReleaseDC(std::ptr::null_mut(), screen);
    if dc.is_null() || bitmap.is_null() {
        if !bitmap.is_null() { DeleteObject(bitmap); }
        if !dc.is_null() { DeleteDC(dc); }
        return None;
    }
    let previous = SelectObject(dc, bitmap);
    let printed = PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT);
    if printed == 0 {
        SelectObject(dc, previous);
        DeleteObject(bitmap);
        DeleteDC(dc);
        return None;
    }

    let width = wall.width() as usize;
    let height = wall.height() as usize;
    let mut bgra = vec![0u8; width.checked_mul(height)?.checked_mul(4)?];
    let mut info: BITMAPINFO = std::mem::zeroed();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: wall.width(),
        biHeight: -wall.height(), // 顶向下，避免额外翻转
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    let read = GetDIBits(
        dc, bitmap, 0, wall.height() as u32,
        bgra.as_mut_ptr() as *mut c_void, &mut info, DIB_RGB_COLORS,
    );
    SelectObject(dc, previous);
    DeleteObject(bitmap);
    DeleteDC(dc);
    if read == 0 { return None; }

    let out_w = target.width() as usize;
    let out_h = target.height() as usize;
    let offset_x = (target.left - wall.left) as usize;
    let offset_y = (target.top - wall.top) as usize;
    let mut rgba = Vec::with_capacity(out_w * out_h * 4);
    for y in 0..out_h {
        let row = (y + offset_y) * width;
        for x in 0..out_w {
            let i = (row + x + offset_x) * 4;
            rgba.extend_from_slice(&[bgra[i + 2], bgra[i + 1], bgra[i], 255]);
        }
    }
    RgbaImage::from_raw(out_w as u32, out_h as u32, rgba)
}

fn wallpaper_path() -> Option<PathBuf> {
    unsafe {
        let mut path = [0u16; 32768];
        if SystemParametersInfoW(
            SPI_GETDESKWALLPAPER, path.len() as u32,
            path.as_mut_ptr() as *mut c_void, 0,
        ) == 0 {
            return None;
        }
        let len = path.iter().position(|c| *c == 0).unwrap_or(path.len());
        if len == 0 { return None; }
        Some(PathBuf::from(String::from_utf16_lossy(&path[..len])))
    }
}

/// 壁纸层不可读时按 Windows 默认「填充」方式从原图渲染；适合静态壁纸兜底。
fn render_wallpaper_file(target: NativeRect) -> Option<RgbaImage> {
    let path = wallpaper_path()?;
    let image = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?.to_rgba8();
    unsafe {
        let virtual_rect = NativeRect {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            right: 0,
            bottom: 0,
        };
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw <= 0 || vh <= 0 { return None; }
        let scale = (vw as f32 / image.width() as f32).max(vh as f32 / image.height() as f32);
        let scaled_w = image.width() as f32 * scale;
        let scaled_h = image.height() as f32 * scale;
        let offset_x = (vw as f32 - scaled_w) * 0.5;
        let offset_y = (vh as f32 - scaled_h) * 0.5;
        let mut out = RgbaImage::new(target.width() as u32, target.height() as u32);
        for y in 0..out.height() {
            for x in 0..out.width() {
                let screen_x = target.left - virtual_rect.left + x as i32;
                let screen_y = target.top - virtual_rect.top + y as i32;
                let sx = (screen_x as f32 - offset_x) / scale;
                let sy = (screen_y as f32 - offset_y) / scale;
                out.put_pixel(x, y, sample(&image, sx, sy, 0.0));
            }
        }
        Some(out)
    }
}

/// 双尺度模糊 + 径向折射/色散 + 冷调、饱和度与轻微提亮。
fn bake(source: RgbaImage, blur: i32) -> RgbaImage {
    let w = (source.width() / 4).max(1);
    let h = (source.height() / 4).max(1);
    let small = image::imageops::resize(&source, w, h, image::imageops::FilterType::Triangle);
    // 背景缩至 1/4 后烘焙，因此设置中的物理像素半径同步除以 4。
    let wide_radius = (blur as f32 / 4.0).clamp(2.0, 16.0);
    let wide = image::imageops::blur(&small, wide_radius);
    let fine = image::imageops::blur(&small, wide_radius * 0.275);
    let mut mixed = RgbaImage::new(w, h);
    for (dst, (a, b)) in mixed.pixels_mut().zip(wide.pixels().zip(fine.pixels())) {
        for c in 0..3 { dst[c] = ((a[c] as u16 + b[c] as u16) / 2) as u8; }
        dst[3] = 255;
    }
    let refraction = (blur as f32 / 10.0).clamp(1.2, 5.0);
    let mut refracted = refract(&mixed, refraction, 0.70);
    for pixel in refracted.pixels_mut() {
        let r = pixel[0] as f32;
        let g = pixel[1] as f32;
        let b = pixel[2] as f32;
        let luminance = 0.299 * r + 0.587 * g + 0.114 * b;
        let adjust = |value: f32, cool: f32| {
            ((luminance + (value - luminance) * 1.30) * 1.05 * cool).clamp(0.0, 255.0) as u8
        };
        pixel[0] = adjust(r, 0.985);
        pixel[1] = adjust(g, 1.005);
        pixel[2] = adjust(b, 1.02);
        pixel[3] = 255;
    }
    refracted
}

fn refract(source: &RgbaImage, strength: f32, chromatic: f32) -> RgbaImage {
    let w = source.width() as f32;
    let h = source.height() as f32;
    let cx = (w - 1.0) * 0.5;
    let cy = (h - 1.0) * 0.5;
    let max_radius = (cx * cx + cy * cy).sqrt().max(1.0);
    let mut out = RgbaImage::new(source.width(), source.height());
    for y in 0..source.height() {
        for x in 0..source.width() {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            let pull = strength * (distance / max_radius).powi(2);
            let factor = (1.0 - pull / distance.max(1.0)).max(0.0);
            let sx = cx + dx * factor;
            let sy = cy + dy * factor;
            let red = sample(source, sx + chromatic, sy, 0.0).0[0];
            let green = sample(source, sx, sy, 0.0).0[1];
            let blue = sample(source, sx - chromatic, sy, 0.0).0[2];
            out.put_pixel(x, y, Rgba([red, green, blue, 255]));
        }
    }
    out
}

fn sample(image: &RgbaImage, x: f32, y: f32, _reserved: f32) -> Rgba<u8> {
    if image.width() == 0 || image.height() == 0 { return Rgba([0, 0, 0, 255]); }
    let x = x.clamp(0.0, image.width() as f32 - 1.0);
    let y = y.clamp(0.0, image.height() as f32 - 1.0);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(image.width() - 1);
    let y1 = (y0 + 1).min(image.height() - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let p00 = image.get_pixel(x0, y0);
    let p10 = image.get_pixel(x1, y0);
    let p01 = image.get_pixel(x0, y1);
    let p11 = image.get_pixel(x1, y1);
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = p00[c] as f32 * (1.0 - fx) + p10[c] as f32 * fx;
        let bottom = p01[c] as f32 * (1.0 - fx) + p11[c] as f32 * fx;
        out[c] = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
    }
    Rgba(out)
}
