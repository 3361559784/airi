use crate::protocol::Bounds;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_MORE_DATA, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

const GDI_TILE_SIZE: i32 = 64;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureResult {
    pub backend: &'static str,
    pub unchanged: bool,
    pub digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub width: i32,
    pub height: i32,
    pub dirty_rects: Vec<Bounds>,
    pub dirty_area_ratio: f64,
    pub elapsed_ms: f64,
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn clamp_bounds(b: &Bounds, width: i32, height: i32) -> Option<Bounds> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let x0 = b.x.clamp(0, width);
    let y0 = b.y.clamp(0, height);
    let x1 = b.x.saturating_add(b.width).clamp(0, width);
    let y1 = b.y.saturating_add(b.height).clamp(0, height);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Bounds {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

fn rect_to_bounds(rect: &RECT, width: i32, height: i32) -> Option<Bounds> {
    clamp_bounds(
        &Bounds {
            x: rect.left,
            y: rect.top,
            width: rect.right.saturating_sub(rect.left),
            height: rect.bottom.saturating_sub(rect.top),
        },
        width,
        height,
    )
}

fn intersect_bounds(a: &Bounds, b: &Bounds) -> Option<Bounds> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.x.saturating_add(a.width).min(b.x.saturating_add(b.width));
    let y1 =
        a.y.saturating_add(a.height)
            .min(b.y.saturating_add(b.height));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Bounds {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// Filters raw desktop dirty rects against an optional ROI (e.g. focused window bounds).
/// Rects completely outside the ROI are discarded; overlapping rects are clipped to the ROI.
pub fn filter_dirty_rects_for_roi(
    rects: &[Bounds],
    width: i32,
    height: i32,
    roi: Option<&Bounds>,
) -> Vec<Bounds> {
    let roi_clamped = roi.and_then(|r| clamp_bounds(r, width, height));
    let mut out = Vec::new();
    for rect in rects {
        let Some(clamped) = clamp_bounds(rect, width, height) else {
            continue;
        };
        if let Some(ref r) = roi_clamped {
            if let Some(hit) = intersect_bounds(&clamped, r) {
                out.push(hit);
            }
        } else {
            out.push(clamped);
        }
    }
    out
}

pub fn dirty_area_ratio(rects: &[Bounds], width: i32, height: i32, roi: Option<&Bounds>) -> f64 {
    let ref_area = roi
        .and_then(|r| clamp_bounds(r, width, height))
        .map(|b| (b.width as f64) * (b.height as f64))
        .unwrap_or_else(|| (width.max(0) as f64) * (height.max(0) as f64));
    if ref_area <= 0.0 {
        return 0.0;
    }
    let dirty_area: f64 = rects
        .iter()
        .map(|r| (r.width.max(0) as f64) * (r.height.max(0) as f64))
        .sum();
    if dirty_area <= 0.0 {
        return 0.0;
    }
    (dirty_area / ref_area).clamp(0.0, 1.0)
}

/// Computes SHA-256 over either the entire BGRA frame or just the rows/columns inside `roi`.
pub fn hash_roi_bgra(bgra: &[u8], width: i32, height: i32, roi: Option<&Bounds>) -> String {
    let Some(clamped) = roi.and_then(|r| clamp_bounds(r, width, height)) else {
        return hex_sha256(bgra);
    };
    let stride = (width as usize) * 4;
    let start_x = (clamped.x as usize) * 4;
    let row_bytes = (clamped.width as usize) * 4;
    let mut hasher = Sha256::new();
    for y in clamped.y..(clamped.y + clamped.height) {
        let offset = (y as usize) * stride + start_x;
        let end = offset + row_bytes;
        if end <= bgra.len() {
            hasher.update(&bgra[offset..end]);
        }
    }
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Tile-grid diff used by the GDI BitBlt fallback to produce approximate dirty rects.
pub fn compute_tile_dirty_rects(
    prev: &[u8],
    curr: &[u8],
    width: i32,
    height: i32,
    tile_size: i32,
) -> Vec<Bounds> {
    if width <= 0 || height <= 0 || tile_size <= 0 || prev.len() != curr.len() {
        return vec![Bounds {
            x: 0,
            y: 0,
            width: width.max(0),
            height: height.max(0),
        }];
    }
    let stride = (width as usize) * 4;
    let mut dirty = Vec::new();
    let mut ty = 0;
    while ty < height {
        let th = tile_size.min(height - ty);
        let mut tx = 0;
        while tx < width {
            let tw = tile_size.min(width - tx);
            let mut changed = false;
            let row_bytes = (tw as usize) * 4;
            let x_byte = (tx as usize) * 4;
            for y in ty..(ty + th) {
                let start = (y as usize) * stride + x_byte;
                let end = start + row_bytes;
                if end <= curr.len() && prev[start..end] != curr[start..end] {
                    changed = true;
                    break;
                }
            }
            if changed {
                dirty.push(Bounds {
                    x: tx,
                    y: ty,
                    width: tw,
                    height: th,
                });
            }
            tx += tile_size;
        }
        ty += tile_size;
    }
    dirty
}

/// Validates a caller-supplied PNG output path before any file system write happens.
///
/// Rejects empty paths, `..` traversal, `:` (Windows alternate data streams), and anything without a
/// `.png` extension. When `allowed_dir` is configured, a relative path resolves against that directory,
/// and the target must land inside it: the containment check runs against the nearest **already
/// existing** ancestor before any directory is created, so a rejected request never leaves new
/// directories on disk. An existing target file that is a symbolic link is refused, so `File::create`
/// cannot follow a link outside the allowed directory.
pub fn resolve_png_output_path(raw: &str, allowed_dir: Option<&Path>) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("screenshot outPath must not be empty".into());
    }
    let path = Path::new(trimmed);
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err("screenshot outPath must not contain '..' components".into());
    }
    let is_png = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err("screenshot outPath must end with a .png extension".into());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "screenshot outPath has no usable file name".to_string())?
        .to_owned();
    if file_name.contains(':') {
        return Err(
            "screenshot outPath file name must not contain ':' (alternate data stream)".into(),
        );
    }
    // Directory components that do not exist yet. They are created only after containment passed, and
    // only below the allowed directory when one is configured.
    let (parent, base): (&Path, &Path) = match path.parent() {
        // `Path::new("shot.png").parent()` is `Some("")`, not `None`; an empty parent means the caller
        // passed a bare file name with no directory at all.
        Some(parent) if !parent.as_os_str().is_empty() => {
            if allowed_dir.is_some() && path.is_relative() {
                // Relative paths resolve against `--allowed-output-dir`, never against the process
                // working directory (even when a directory of the same name happens to exist in cwd).
                (parent, Path::new(""))
            } else {
                // The nearest existing ancestor of the parent is the containment base. Absolute
                // Windows paths always reach their drive root; a relative path with no existing
                // ancestor falls back to the implicit base.
                let base = parent
                    .ancestors()
                    .find(|candidate| candidate.is_dir())
                    .unwrap_or(Path::new(""));
                (parent, base)
            }
        }
        _ => (Path::new(""), Path::new("")),
    };
    // Only plain directory names may be created below the containment base. A `Prefix` (UNC host or
    // drive letter, e.g. `\\nonexistent\share` or `Q:\`) or a `RootDir` component that survived into
    // `remaining` would make `PathBuf::join` replace the resolved base entirely and escape the
    // allowed directory, so anything but `Normal` is rejected outright.
    let collect_plain_dirs = |dir: &Path| -> Result<Vec<std::ffi::OsString>, String> {
        let mut parts = Vec::new();
        for component in dir.components() {
            match component {
                Component::Normal(name) => parts.push(name.to_owned()),
                Component::ParentDir => {
                    return Err("screenshot outPath must not contain '..' components".into())
                }
                Component::Prefix(_) | Component::RootDir | Component::CurDir => return Err(
                    "screenshot outPath directory must be plain names below the allowed directory"
                        .into(),
                ),
            }
        }
        Ok(parts)
    };
    let remaining: Vec<std::ffi::OsString> = if base.as_os_str().is_empty() {
        collect_plain_dirs(parent)?
    } else {
        collect_plain_dirs(
            parent
                .strip_prefix(base)
                .map_err(|_| "screenshot outPath is not comparable to its ancestor".to_string())?,
        )?
    };
    if remaining
        .iter()
        .any(|part| part.to_string_lossy().contains(':'))
    {
        return Err("screenshot outPath directory name must not contain ':'".into());
    }
    match allowed_dir {
        Some(dir) => {
            let canon_dir = dir
                .canonicalize()
                .map_err(|err| format!("--allowed-output-dir is not usable: {err}"))?;
            let canon_base = if base.as_os_str().is_empty() {
                canon_dir.clone()
            } else {
                let canon = base
                    .canonicalize()
                    .map_err(|err| format!("resolve output dir failed: {err}"))?;
                if !canon.starts_with(&canon_dir) {
                    return Err("screenshot outPath escapes --allowed-output-dir".into());
                }
                canon
            };
            // Containment is now proven for everything that already exists on disk; only plain-name
            // directories inside the allowed tree may still be created from here on.
            let mut target = canon_base;
            for part in remaining {
                target = target.join(part);
                std::fs::create_dir_all(&target)
                    .map_err(|err| format!("create output dir failed: {err}"))?;
                let canon = target
                    .canonicalize()
                    .map_err(|err| format!("resolve output dir failed: {err}"))?;
                if !canon.starts_with(&canon_dir) {
                    return Err("screenshot outPath escapes --allowed-output-dir".into());
                }
                target = canon;
            }
            let target = target.join(&file_name);
            if let Ok(meta) = std::fs::symlink_metadata(&target) {
                if meta.is_symlink() {
                    return Err("screenshot outPath target is a symbolic link".into());
                }
            }
            Ok(target)
        }
        None => {
            let mut target = base.to_path_buf();
            for part in remaining {
                target = target.join(part);
                std::fs::create_dir_all(&target)
                    .map_err(|err| format!("create output dir failed: {err}"))?;
            }
            let target = target.join(&file_name);
            if let Ok(meta) = std::fs::symlink_metadata(&target) {
                if meta.is_symlink() {
                    return Err("screenshot outPath target is a symbolic link".into());
                }
            }
            Ok(target)
        }
    }
}

fn write_png(
    out_path: Option<&str>,
    bgra: &[u8],
    width: i32,
    height: i32,
    allowed_dir: Option<&Path>,
) -> Result<Option<String>, String> {
    let Some(target) = out_path.filter(|p| !p.trim().is_empty()) else {
        return Ok(None);
    };
    let path = resolve_png_output_path(target, allowed_dir)?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = File::create(&path).map_err(|e| format!("create png failed: {e}"))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut png_writer = encoder
        .write_header()
        .map_err(|e| format!("png header: {e}"))?;

    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "screen dimensions overflow the frame buffer".to_string())?;
    if bgra.len() != expected {
        return Err(format!(
            "frame buffer size mismatch: got {} bytes, expected {expected}",
            bgra.len()
        ));
    }
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for px in bgra.as_chunks::<4>().0 {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }
    png_writer
        .write_image_data(&rgb)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

struct FrameReleaseGuard {
    duplication: IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = self.duplication.ReleaseFrame();
        }
    }
}

struct DxgiDuplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    width: i32,
    height: i32,
    has_frame: bool,
    last_bgra: Option<Vec<u8>>,
    last_bgra_stale: bool,
    last_digest: Option<String>,
    last_roi: Option<Bounds>,
}

impl DxgiDuplicator {
    fn new() -> Result<Self, String> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;

            let device =
                device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
            let context =
                context.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;

            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("QI IDXGIDevice failed: {e}"))?;
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("GetAdapter failed: {e}"))?;
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs(0) failed: {e}"))?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| format!("QI IDXGIOutput1 failed: {e}"))?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput failed: {e}"))?;

            let desc = duplication.GetDesc();
            let width = desc.ModeDesc.Width as i32;
            let height = desc.ModeDesc.Height as i32;
            if width <= 0 || height <= 0 {
                return Err(format!(
                    "DXGI output returned invalid dimensions: {width}x{height}"
                ));
            }

            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                width,
                height,
                has_frame: false,
                last_bgra: None,
                last_bgra_stale: true,
                last_digest: None,
                last_roi: None,
            })
        }
    }

    fn collect_raw_dirty_rects(&self) -> Vec<Bounds> {
        let mut rects = Vec::new();
        unsafe {
            let mut dirty_bytes_needed = 0u32;
            let probe_dirty = self.duplication.GetFrameDirtyRects(
                0,
                std::ptr::null_mut(),
                &mut dirty_bytes_needed,
            );
            let elem_size = std::mem::size_of::<RECT>();
            if (probe_dirty.is_ok()
                || probe_dirty.as_ref().err().map(|e| e.code()) == Some(DXGI_ERROR_MORE_DATA))
                && dirty_bytes_needed > 0
                && elem_size > 0
            {
                let count = (dirty_bytes_needed as usize).div_ceil(elem_size);
                let mut buf = vec![RECT::default(); count];
                let mut actual = 0u32;
                if self
                    .duplication
                    .GetFrameDirtyRects((count * elem_size) as u32, buf.as_mut_ptr(), &mut actual)
                    .is_ok()
                {
                    let n = (actual as usize) / elem_size;
                    for r in buf.iter().take(n) {
                        if let Some(b) = rect_to_bounds(r, self.width, self.height) {
                            rects.push(b);
                        }
                    }
                }
            }

            let mut move_bytes_needed = 0u32;
            let probe_move =
                self.duplication
                    .GetFrameMoveRects(0, std::ptr::null_mut(), &mut move_bytes_needed);
            let move_size = std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
            if (probe_move.is_ok()
                || probe_move.as_ref().err().map(|e| e.code()) == Some(DXGI_ERROR_MORE_DATA))
                && move_bytes_needed > 0
                && move_size > 0
            {
                let count = (move_bytes_needed as usize).div_ceil(move_size);
                let mut buf = vec![DXGI_OUTDUPL_MOVE_RECT::default(); count];
                let mut actual = 0u32;
                if self
                    .duplication
                    .GetFrameMoveRects((count * move_size) as u32, buf.as_mut_ptr(), &mut actual)
                    .is_ok()
                {
                    let n = (actual as usize) / move_size;
                    for m in buf.iter().take(n) {
                        if let Some(b) = rect_to_bounds(&m.DestinationRect, self.width, self.height)
                        {
                            rects.push(b);
                        }
                    }
                }
            }
        }
        rects
    }

    fn copy_resource_to_bgra(&mut self, resource: &IDXGIResource) -> Result<Vec<u8>, String> {
        unsafe {
            let texture: ID3D11Texture2D = resource
                .cast()
                .map_err(|e| format!("QI ID3D11Texture2D failed: {e}"))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let tex_w = desc.Width as i32;
            let tex_h = desc.Height as i32;
            if tex_w != self.width || tex_h != self.height {
                self.width = tex_w;
                self.height = tex_h;
                self.staging = None;
            }

            if self.staging.is_none() {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                desc.MipLevels = 1;
                desc.ArraySize = 1;
                let mut staging_tex: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut staging_tex))
                    .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
                self.staging = staging_tex;
            }

            let staging = self
                .staging
                .as_ref()
                .ok_or_else(|| "DXGI staging texture missing".to_string())?;
            let staging_res: ID3D11Resource = staging
                .cast()
                .map_err(|e| format!("QI staging ID3D11Resource failed: {e}"))?;
            let src_res: ID3D11Resource = texture
                .cast()
                .map_err(|e| format!("QI src ID3D11Resource failed: {e}"))?;
            self.context.CopyResource(&staging_res, &src_res);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging failed: {e}"))?;

            let row_bytes = (self.width as usize)
                .checked_mul(4)
                .ok_or("texture row size overflows")?;
            let row_pitch = mapped.RowPitch as usize;
            let frame_bytes = row_bytes
                .checked_mul(self.height as usize)
                .ok_or("frame buffer size overflows")?;
            let mut bgra = vec![0u8; frame_bytes];
            if !mapped.pData.is_null() && row_pitch >= row_bytes {
                let src_base = mapped.pData as *const u8;
                for y in 0..(self.height as usize) {
                    let src_row = src_base.add(y * row_pitch);
                    let dst_off = y * row_bytes;
                    std::ptr::copy_nonoverlapping(
                        src_row,
                        bgra.as_mut_ptr().add(dst_off),
                        row_bytes,
                    );
                }
            }
            self.context.Unmap(&staging_res, 0);
            Ok(bgra)
        }
    }

    fn capture(
        &mut self,
        out_path: Option<&str>,
        delta_only: bool,
        last_digest: Option<&str>,
        roi_bounds: Option<&Bounds>,
        t0: Instant,
        allowed_dir: Option<&Path>,
    ) -> Result<DxgiCaptureOutcome, String> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let attempts = if self.has_frame { 1 } else { 3 };
        let timeout_ms = if self.has_frame { 16 } else { 150 };

        let mut acquired = false;
        for _ in 0..attempts {
            let hr = unsafe {
                self.duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            };
            match hr {
                Ok(()) => {
                    acquired = true;
                    break;
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if self.has_frame {
                        break;
                    }
                    continue;
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Ok(DxgiCaptureOutcome::AccessLost);
                }
                Err(e) => {
                    return Err(format!("AcquireNextFrame failed: {e}"));
                }
            }
        }

        if !acquired {
            // DXGI_ERROR_WAIT_TIMEOUT: no new desktop frame since previous acquire.
            if self.has_frame && !self.last_bgra_stale {
                if let Some(bgra) = self.last_bgra.as_ref() {
                    let roi_eq = self.last_roi.as_ref() == roi_bounds;
                    let digest = if roi_eq {
                        self.last_digest.clone().unwrap_or_else(|| {
                            hash_roi_bgra(bgra, self.width, self.height, roi_bounds)
                        })
                    } else {
                        hash_roi_bgra(bgra, self.width, self.height, roi_bounds)
                    };
                    self.last_digest = Some(digest.clone());
                    self.last_roi = roi_bounds.cloned();

                    if delta_only && delta_digest_matches(last_digest, digest.as_str()) {
                        return Ok(DxgiCaptureOutcome::Captured(CaptureResult {
                            backend: "dxgi",
                            unchanged: true,
                            digest,
                            path: None,
                            width: self.width,
                            height: self.height,
                            dirty_rects: Vec::new(),
                            dirty_area_ratio: 0.0,
                            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        }));
                    }
                    let saved_path =
                        match write_png(out_path, bgra, self.width, self.height, allowed_dir) {
                            Ok(path) => path,
                            Err(err) => return Ok(DxgiCaptureOutcome::OutputError(err)),
                        };
                    return Ok(DxgiCaptureOutcome::Captured(CaptureResult {
                        backend: "dxgi",
                        unchanged: false,
                        digest,
                        path: saved_path,
                        width: self.width,
                        height: self.height,
                        dirty_rects: Vec::new(),
                        dirty_area_ratio: 0.0,
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    }));
                }
            }
            return Ok(DxgiCaptureOutcome::FallbackNeeded);
        }

        let _release_guard = FrameReleaseGuard {
            duplication: self.duplication.clone(),
        };
        let raw_dirty_rects = self.collect_raw_dirty_rects();
        let raw_has_dirty = !raw_dirty_rects.is_empty();
        let effective_dirty_rects =
            filter_dirty_rects_for_roi(&raw_dirty_rects, self.width, self.height, roi_bounds);
        let ratio = dirty_area_ratio(&effective_dirty_rects, self.width, self.height, roi_bounds);

        let roi_eq = self.last_roi.as_ref() == roi_bounds;
        if delta_only && self.has_frame && effective_dirty_rects.is_empty() && roi_eq {
            if raw_has_dirty {
                self.last_bgra_stale = true;
            }
            let prev_digest = self.last_digest.clone().unwrap_or_default();
            if delta_digest_matches(last_digest, prev_digest.as_str()) {
                return Ok(DxgiCaptureOutcome::Captured(CaptureResult {
                    backend: "dxgi",
                    unchanged: true,
                    digest: prev_digest,
                    path: None,
                    width: self.width,
                    height: self.height,
                    dirty_rects: Vec::new(),
                    dirty_area_ratio: 0.0,
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                }));
            }
        }

        let resource =
            resource.ok_or_else(|| "AcquireNextFrame returned null resource".to_string())?;
        let bgra = self.copy_resource_to_bgra(&resource)?;
        let digest = hash_roi_bgra(&bgra, self.width, self.height, roi_bounds);

        self.has_frame = true;
        self.last_bgra_stale = false;
        self.last_digest = Some(digest.clone());
        self.last_roi = roi_bounds.cloned();

        if delta_only && delta_digest_matches(last_digest, digest.as_str()) {
            self.last_bgra = Some(bgra);
            return Ok(DxgiCaptureOutcome::Captured(CaptureResult {
                backend: "dxgi",
                unchanged: true,
                digest,
                path: None,
                width: self.width,
                height: self.height,
                dirty_rects: effective_dirty_rects,
                dirty_area_ratio: ratio,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            }));
        }

        let saved_path = match write_png(out_path, &bgra, self.width, self.height, allowed_dir) {
            Ok(path) => path,
            Err(err) => {
                self.last_bgra = Some(bgra);
                return Ok(DxgiCaptureOutcome::OutputError(err));
            }
        };
        self.last_bgra = Some(bgra);

        Ok(DxgiCaptureOutcome::Captured(CaptureResult {
            backend: "dxgi",
            unchanged: false,
            digest,
            path: saved_path,
            width: self.width,
            height: self.height,
            dirty_rects: effective_dirty_rects,
            dirty_area_ratio: ratio,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        }))
    }
}

pub fn delta_digest_matches(last_digest: Option<&str>, current_digest: &str) -> bool {
    !current_digest.is_empty() && last_digest == Some(current_digest)
}

enum DxgiCaptureOutcome {
    Captured(CaptureResult),
    OutputError(String),
    AccessLost,
    FallbackNeeded,
}

pub struct ScreenCapturer {
    dxgi: Option<DxgiDuplicator>,
    dxgi_disabled: bool,
    gdi_last_bgra: Option<Vec<u8>>,
    gdi_last_dims: (i32, i32),
    allowed_output_dir: Option<PathBuf>,
}

impl Default for ScreenCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCapturer {
    pub fn new() -> Self {
        Self {
            dxgi: None,
            dxgi_disabled: false,
            gdi_last_bgra: None,
            gdi_last_dims: (0, 0),
            allowed_output_dir: None,
        }
    }

    /// Restricts `screenshot` writes to one directory. `None` still enforces the `.png` and
    /// `..` rules, only the containment check needs this setting.
    pub fn set_allowed_output_dir(&mut self, dir: Option<PathBuf>) {
        self.allowed_output_dir = dir;
    }

    pub fn capture_screen_png(
        &mut self,
        out_path: Option<&str>,
        delta_only: bool,
        last_digest: Option<&str>,
        roi_bounds: Option<&Bounds>,
    ) -> Result<CaptureResult, String> {
        let t0 = Instant::now();
        // Owned so the GDI fallback can still take `&mut self` while the directory lives on.
        let allowed_dir = self.allowed_output_dir.clone();

        if !self.dxgi_disabled {
            if self.dxgi.is_none() {
                match DxgiDuplicator::new() {
                    Ok(dup) => self.dxgi = Some(dup),
                    Err(_) => {
                        self.dxgi_disabled = true;
                    }
                }
            }

            if let Some(mut dup) = self.dxgi.take() {
                match dup.capture(
                    out_path,
                    delta_only,
                    last_digest,
                    roi_bounds,
                    t0,
                    allowed_dir.as_deref(),
                ) {
                    Ok(DxgiCaptureOutcome::Captured(res)) => {
                        self.dxgi = Some(dup);
                        return Ok(res);
                    }
                    Ok(DxgiCaptureOutcome::OutputError(err)) => {
                        // A rejected output path or file-write error is not a DXGI failure; keep
                        // the duplicator active instead of permanently downgrading to GDI.
                        self.dxgi = Some(dup);
                        return Err(err);
                    }
                    Ok(DxgiCaptureOutcome::AccessLost) => {
                        drop(dup);
                        if let Ok(mut fresh) = DxgiDuplicator::new() {
                            match fresh.capture(
                                out_path,
                                delta_only,
                                last_digest,
                                roi_bounds,
                                t0,
                                allowed_dir.as_deref(),
                            ) {
                                Ok(DxgiCaptureOutcome::Captured(res)) => {
                                    self.dxgi = Some(fresh);
                                    return Ok(res);
                                }
                                Ok(DxgiCaptureOutcome::OutputError(err)) => {
                                    self.dxgi = Some(fresh);
                                    return Err(err);
                                }
                                _ => {
                                    self.dxgi = Some(fresh);
                                }
                            }
                        }
                    }
                    Ok(DxgiCaptureOutcome::FallbackNeeded) => {
                        self.dxgi = Some(dup);
                    }
                    Err(_) => {
                        self.dxgi_disabled = true;
                    }
                }
            }
        }

        self.capture_gdi_bitblt(
            out_path,
            delta_only,
            last_digest,
            roi_bounds,
            t0,
            allowed_dir.as_deref(),
        )
    }

    fn capture_gdi_bitblt(
        &mut self,
        out_path: Option<&str>,
        delta_only: bool,
        last_digest: Option<&str>,
        roi_bounds: Option<&Bounds>,
        t0: Instant,
        allowed_dir: Option<&Path>,
    ) -> Result<CaptureResult, String> {
        unsafe {
            let width = GetSystemMetrics(SM_CXSCREEN);
            let height = GetSystemMetrics(SM_CYSCREEN);
            if width <= 0 || height <= 0 {
                return Err("Invalid screen dimensions".into());
            }

            let hdc_screen = GetDC(None);
            if hdc_screen.0.is_null() {
                return Err("GetDC failed".into());
            }
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_invalid() {
                ReleaseDC(None, hdc_screen);
                return Err("CreateCompatibleDC failed".into());
            }
            let hbm = CreateCompatibleBitmap(hdc_screen, width, height);
            if hbm.is_invalid() {
                let _ = DeleteDC(hdc_mem);
                ReleaseDC(None, hdc_screen);
                return Err("CreateCompatibleBitmap failed".into());
            }
            let old = SelectObject(hdc_mem, hbm);

            let blt_ok = BitBlt(hdc_mem, 0, 0, width, height, hdc_screen, 0, 0, SRCCOPY).is_ok();
            // Win32 GetDIBits requires the bitmap not to be selected into a DC during readback.
            SelectObject(hdc_mem, old);

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = width;
            bmi.bmiHeader.biHeight = -height; // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;

            let frame_bytes = (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| "screen dimensions overflow the frame buffer".to_string())?;
            let mut bgra = vec![0u8; frame_bytes];
            let lines = if blt_ok {
                GetDIBits(
                    hdc_mem,
                    hbm,
                    0,
                    height as u32,
                    Some(bgra.as_mut_ptr().cast()),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };

            let _ = DeleteObject(hbm);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);

            if !blt_ok || lines == 0 {
                return Err("BitBlt/GetDIBits screen capture failed".into());
            }

            let raw_dirty = if self.gdi_last_dims == (width, height) {
                if let Some(prev) = self.gdi_last_bgra.as_ref() {
                    compute_tile_dirty_rects(prev, &bgra, width, height, GDI_TILE_SIZE)
                } else {
                    vec![Bounds {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    }]
                }
            } else {
                vec![Bounds {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }]
            };
            let dirty_rects = filter_dirty_rects_for_roi(&raw_dirty, width, height, roi_bounds);
            let ratio = dirty_area_ratio(&dirty_rects, width, height, roi_bounds);
            let digest = hash_roi_bgra(&bgra, width, height, roi_bounds);

            self.gdi_last_bgra = Some(bgra);
            self.gdi_last_dims = (width, height);

            if delta_only && last_digest == Some(digest.as_str()) {
                return Ok(CaptureResult {
                    backend: "gdi-bitblt",
                    unchanged: true,
                    digest,
                    path: None,
                    width,
                    height,
                    dirty_rects,
                    dirty_area_ratio: ratio,
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                });
            }

            let bgra_ref = self.gdi_last_bgra.as_deref().unwrap_or(&[]);
            let saved_path = write_png(out_path, bgra_ref, width, height, allowed_dir)?;

            Ok(CaptureResult {
                backend: "gdi-bitblt",
                unchanged: false,
                digest,
                path: saved_path,
                width,
                height,
                dirty_rects,
                dirty_area_ratio: ratio,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_dirty_rects_ignores_outside_roi_and_clips_overlap() {
        let roi = Bounds {
            x: 100,
            y: 100,
            width: 200,
            height: 150,
        };
        let rects = vec![
            Bounds {
                x: 0,
                y: 0,
                width: 50,
                height: 50,
            }, // completely outside (e.g. taskbar clock)
            Bounds {
                x: 80,
                y: 120,
                width: 40,
                height: 30,
            }, // partially overlapping left edge
            Bounds {
                x: 150,
                y: 150,
                width: 50,
                height: 50,
            }, // completely inside
        ];
        let filtered = filter_dirty_rects_for_roi(&rects, 1920, 1080, Some(&roi));
        assert_eq!(
            filtered,
            vec![
                Bounds {
                    x: 100,
                    y: 120,
                    width: 20,
                    height: 30
                },
                Bounds {
                    x: 150,
                    y: 150,
                    width: 50,
                    height: 50
                },
            ]
        );
        let ratio = dirty_area_ratio(&filtered, 1920, 1080, Some(&roi));
        let expected = (600.0 + 2500.0) / (200.0 * 150.0);
        assert!((ratio - expected).abs() < 1e-6);
    }

    #[test]
    fn hash_roi_bgra_ignores_outside_roi_micro_animations() {
        let w = 16;
        let h = 16;
        let mut frame1 = vec![10u8; (w * h * 4) as usize];
        let mut frame2 = frame1.clone();
        // Mutate pixel (0, 0) outside ROI (4, 4, 8, 8)
        frame2[0] = 255;
        frame2[1] = 0;
        let roi = Bounds {
            x: 4,
            y: 4,
            width: 8,
            height: 8,
        };
        assert_eq!(
            hash_roi_bgra(&frame1, w, h, Some(&roi)),
            hash_roi_bgra(&frame2, w, h, Some(&roi))
        );
        assert_ne!(
            hash_roi_bgra(&frame1, w, h, None),
            hash_roi_bgra(&frame2, w, h, None)
        );
        // Mutate pixel inside ROI -> digest changes
        frame1[(5 * w * 4 + 5 * 4) as usize] = 99;
        assert_ne!(
            hash_roi_bgra(&frame1, w, h, Some(&roi)),
            hash_roi_bgra(&frame2, w, h, Some(&roi))
        );
    }

    #[test]
    fn compute_tile_dirty_rects_detects_single_tile_change() {
        let w = 128;
        let h = 128;
        let prev = vec![0u8; (w * h * 4) as usize];
        let mut curr = prev.clone();
        // Flip one pixel in bottom-right tile (64, 64, 64, 64)
        let idx = ((70 * w + 80) * 4) as usize;
        curr[idx] = 42;
        let dirty = compute_tile_dirty_rects(&prev, &curr, w, h, 64);
        assert_eq!(
            dirty,
            vec![Bounds {
                x: 64,
                y: 64,
                width: 64,
                height: 64
            }]
        );
    }
}

#[cfg(test)]
mod png_output_path_tests {
    use super::*;

    #[test]
    fn rejects_empty_traversal_and_wrong_extension() {
        assert!(resolve_png_output_path("", None).is_err());
        assert!(resolve_png_output_path("   ", None).is_err());
        assert!(resolve_png_output_path("shots/../evil.png", None).is_err());
        assert!(resolve_png_output_path("C://temp//frame.bmp", None).is_err());
        assert!(resolve_png_output_path("frame", None).is_err());
    }

    #[test]
    fn rejects_alternate_data_stream_colons() {
        assert!(resolve_png_output_path("C://temp//innocent.txt:hidden.png", None).is_err());
        let base = std::env::temp_dir().join("airi-cun-allowed-test");
        std::fs::create_dir_all(&base).unwrap();
        let ads = base.join("innocent.txt:hidden.png");
        assert!(resolve_png_output_path(ads.to_str().unwrap(), Some(&base)).is_err());
    }

    #[test]
    fn accepts_png_targets_without_an_allowed_dir() {
        let resolved = resolve_png_output_path("C://temp//shots//frame.PNG", None).unwrap();
        assert_eq!(resolved, PathBuf::from("C://temp//shots//frame.PNG"));
    }

    #[test]
    fn keeps_allowed_dir_targets_inside_the_directory() {
        let base = std::env::temp_dir().join("airi-cun-allowed-test");
        std::fs::create_dir_all(&base).unwrap();
        let inside = base.join("out").join("frame.png");
        let resolved = resolve_png_output_path(inside.to_str().unwrap(), Some(&base)).unwrap();
        assert!(resolved.starts_with(base.canonicalize().unwrap()));
        assert!(resolved.to_string_lossy().ends_with("frame.png"));
    }

    #[test]
    fn resolves_bare_relative_names_inside_the_allowed_directory() {
        let base = std::env::temp_dir().join("airi-cun-allowed-test");
        std::fs::create_dir_all(&base).unwrap();
        let resolved = resolve_png_output_path("shot.png", Some(&base)).unwrap();
        assert_eq!(resolved, base.canonicalize().unwrap().join("shot.png"));
    }

    #[test]
    fn rejects_targets_outside_the_allowed_directory_without_creating_directories() {
        let base = std::env::temp_dir().join("airi-cun-allowed-test");
        std::fs::create_dir_all(&base).unwrap();
        let outside = std::env::temp_dir().join("airi-cun-escape.png");
        assert!(resolve_png_output_path(outside.to_str().unwrap(), Some(&base)).is_err());
        // P0 regression: a rejected escape must not leave the not-yet-existing parent on disk.
        let uncreated_parent = std::env::temp_dir().join("airi-cun-never-created");
        let attempt = uncreated_parent.join("shot.png");
        let _ = std::fs::remove_dir_all(&uncreated_parent);
        assert!(resolve_png_output_path(attempt.to_str().unwrap(), Some(&base)).is_err());
        assert!(!uncreated_parent.exists());
        let traversal = Path::new(&base)
            .join("sub")
            .join("..")
            .join("..")
            .join("escape.png");
        assert!(resolve_png_output_path(traversal.to_str().unwrap(), Some(&base)).is_err());
    }

    #[test]
    fn rejects_prefix_components_that_would_replace_the_allowed_base() {
        let base = std::env::temp_dir().join("airi-cun-allowed-test");
        std::fs::create_dir_all(&base).unwrap();
        // A UNC path whose host does not exist, and a path on a nonexistent drive, both have no
        // existing ancestor on disk. Their `Component::Prefix` must not survive into the creation
        // loop, where `PathBuf::join` would replace the allowed base outright.
        assert!(resolve_png_output_path(
            "\\\\nonexistent-airi-cun-host\\share\\shot.png",
            Some(&base)
        )
        .is_err());
        assert!(
            resolve_png_output_path("\\\\.\\Unc-Volume\\missing\\shot.png", Some(&base)).is_err()
        );
        // A drive letter that does not exist on the test host fails the same way; the exact letter
        // does not matter because the ancestor lookup finds nothing before the prefix check.
        assert!(resolve_png_output_path("q:\\missing\\shot.png", Some(&base)).is_err());
    }

    #[test]
    fn resolves_relative_subpaths_against_allowed_dir_even_when_matching_cwd_dir_exists() {
        let base = std::env::temp_dir().join("airi-cun-relative-cwd-collision");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // `src` exists inside the crate working directory (`services/computer-use-native/src`),
        // outside `base`. A relative `src/shot.png` must still resolve inside `base`.
        assert!(Path::new("src").is_dir());
        let resolved = resolve_png_output_path("src/shot.png", Some(&base)).unwrap();
        let canon_base = base.canonicalize().unwrap();
        assert!(resolved.starts_with(&canon_base));
        assert!(resolved.ends_with(Path::new("src").join("shot.png")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn delta_digest_matches_requires_an_explicit_matching_digest() {
        assert!(!delta_digest_matches(None, "abc123"));
        assert!(!delta_digest_matches(Some(""), ""));
        assert!(!delta_digest_matches(Some("other"), "abc123"));
        assert!(delta_digest_matches(Some("abc123"), "abc123"));
    }

    #[test]
    fn rejects_a_target_that_is_already_a_symbolic_link() {
        let base = std::env::temp_dir().join("airi-cun-allowed-test");
        std::fs::create_dir_all(&base).unwrap();
        let real = base.join("real-target.png");
        std::fs::write(&real, b"png").unwrap();
        let link = base.join("link.png");
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&real, &link).is_ok() {
            assert!(resolve_png_output_path(link.to_str().unwrap(), Some(&base)).is_err());
            let _ = std::fs::remove_file(&link);
        }
        let _ = std::fs::remove_file(&real);
    }
}
