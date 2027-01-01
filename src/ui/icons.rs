//! 代理页策略组的图标：订阅里写的 `icon`，内嵌的 `data:` 或 http(s) 网址。内容来自订阅和网上，
//! 大小和尺寸有上限、SVG 不许读本机文件，认不出的就不画。网址可能带令牌，不进日志。

use super::{STATE, probe, proxies};
use crate::store::write_private;
use crate::subscription::{b64_decode, percent_decode};
use crate::update::hex;
use aws_lc_rs::digest::{SHA256, digest};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

/// 原始内容的上限；常见图标几十 KB
const LIMIT: usize = 512 << 10;
/// 位图边长上限：解开后最多 4 MB
const MAX_SIDE: u32 = 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Icons {
    /// 位图缩到多大（物理像素）。软件渲染器缩放是最近邻，得先缩好
    pub px: u32,
    /// 混合端口
    pub port: u16,
    /// 下载下来的原文件放这里
    pub dir: Option<PathBuf>,
    /// 按 `icon` 原文记着；下载中、认不出的是空图
    /// ponytail: 下载失败的这个窗口里不再试，重开才试
    loaded: HashMap<String, Image>,
}

impl Icons {
    pub fn get(&mut self, source: &str) -> Image {
        if source.is_empty() {
            return Image::default();
        }
        if let Some(image) = self.loaded.get(source) {
            return image.clone();
        }
        let image = if source.starts_with("https://") || source.starts_with("http://") {
            fetch(source.into(), self.port, self.dir.clone());
            Image::default()
        } else {
            inline(source)
                .and_then(|data| decode(&data, self.px()))
                .unwrap_or_default()
        };
        self.loaded.insert(source.into(), image.clone());
        image
    }

    /// 窗口还没报缩放倍数时按 1 倍算
    fn px(&self) -> u32 {
        self.px.max(20)
    }
}

/// 后台取网址图标：盘上有就读盘上的，没有经混合端口下载。回界面线程解开，解得开的才存盘
/// ponytail: 一个图标一个线程；缓存不过期也不清理，同一网址换了图要删数据目录里的 `icons`
fn fetch(url: String, port: u16, dir: Option<PathBuf>) {
    std::thread::spawn(move || {
        let path = dir.map(|d| d.join(hex(digest(&SHA256, url.as_bytes()))));
        let cached = path.as_ref().and_then(|p| std::fs::read(p).ok());
        let fresh = cached.is_none();
        let data = cached.or_else(|| download(port, &url));
        let _ = slint::invoke_from_event_loop(move || {
            STATE.with_borrow_mut(|s| {
                let Some(data) = data else { return };
                let Some(image) = decode(&data, s.icons.px()) else {
                    return;
                };
                if fresh && let Some(path) = path {
                    // 存不下只是下次再下
                    let _ = path.parent().map(std::fs::create_dir_all);
                    let _ = write_private(&path, &data);
                }
                s.icons.loaded.insert(url, image);
                proxies::show_icons(s);
            });
        });
    });
}

fn download(port: u16, url: &str) -> Option<Vec<u8>> {
    let mut response = probe::agent(port, TIMEOUT, 5)?.get(url).call().ok()?;
    if response.status() != 200 {
        return None;
    }
    let body = response.body_mut().with_config().limit(LIMIT as u64);
    body.read_to_vec().ok()
}

/// `data:[类型][;base64],内容` 里的内容
fn inline(source: &str) -> Option<Vec<u8>> {
    let (head, body) = source.strip_prefix("data:")?.split_once(',')?;
    match head.ends_with(";base64") {
        true => b64_decode(body),
        false => Some(percent_decode(body).into_bytes()),
    }
}

fn decode(data: &[u8], px: u32) -> Option<Image> {
    if data.len() > LIMIT {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    if reader.format().is_none() {
        return svg(data);
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    let mut picture = reader.decode().ok()?;
    if picture.width() > px || picture.height() > px {
        picture = picture.thumbnail(px, px);
    }
    let picture = picture.into_rgba8();
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        picture.as_raw(),
        picture.width(),
        picture.height(),
    );
    Some(Image::from_rgba8(buffer))
}

/// usvg 缺省按 `<image href>` 读本机文件：先解析一遍，要读的整张不画
fn svg(data: &[u8]) -> Option<Image> {
    let external = AtomicBool::new(false);
    let mut options = usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| {
        external.store(true, Relaxed);
        None
    });
    usvg::Tree::from_data(data, &options).ok()?;
    drop(options);
    if external.load(Relaxed) {
        return None;
    }
    Image::load_from_svg_data(data).ok()
}
