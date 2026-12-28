//! Primary display only. Construct on the capture thread after user approval.
//! A denied or lost desktop is an error, never a reason to switch capture APIs.
use image::{
    RgbImage,
    imageops::{FilterType, resize},
};
use std::{io, mem::size_of, ptr, slice};
use windows::{
    Win32::{
        Foundation::{E_NOINTERFACE, HMODULE, POINT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::*,
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{Interface, Result as WinResult},
};

const MAX_PIXELS: u64 = 3840 * 2160;

pub struct Desktop {
    primary: PrimaryDisplay,
    duplication: Option<Duplication>,
    surface: Surface,
    previous: Option<RgbImage>,
}

impl Desktop {
    pub fn new() -> io::Result<Self> {
        let _dpi = PhysicalPixels::new()?;
        let primary = PrimaryDisplay::current()?;
        let (width, height) = primary.size;
        if width <= 0
            || height <= 0
            || width > 16384
            || height > 16384
            || width as u64 * height as u64 > MAX_PIXELS * 4
        {
            return Err(io::Error::other("unsupported primary display size"));
        }
        let duplication = match Duplication::new(primary) {
            Ok(dup) => Some(dup),
            Err(e) if matches!(e.code(), DXGI_ERROR_UNSUPPORTED | E_NOINTERFACE) => None,
            Err(e) => return Err(io::Error::other(e)),
        };
        Ok(Self {
            primary,
            duplication,
            surface: Surface::new(width, height)?,
            previous: None,
        })
    }

    pub fn backend(&self) -> &'static str {
        if self.duplication.is_some() {
            "DXGI"
        } else {
            "GDI"
        }
    }

    pub fn next(&mut self) -> io::Result<RgbImage> {
        let _dpi = PhysicalPixels::new()?;
        self.primary.check(PrimaryDisplay::current()?)?;
        let surface = &mut self.surface;
        let cursor = if let Some(dup) = self.duplication.as_mut() {
            match dup.grab(surface, self.previous.is_some())? {
                Some(cursor) => cursor,
                None => {
                    return self.previous.clone().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::TimedOut, "no initial desktop frame")
                    });
                }
            }
        } else {
            surface.blit()?;
            true
        };
        if cursor {
            surface.draw_cursor();
        }
        let rgb = surface.rgb()?;
        // GetDC(None) follows the primary monitor. Discard this frame if the
        // desktop changed during capture, even between equal-sized displays.
        self.primary.check(PrimaryDisplay::current()?)?;
        if self.duplication.is_some() {
            self.previous = Some(rgb.clone());
        }
        Ok(rgb)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PrimaryDisplay {
    monitor: HMONITOR,
    size: (i32, i32),
}

impl PrimaryDisplay {
    fn current() -> io::Result<Self> {
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if monitor.is_invalid()
            || !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool()
            || info.dwFlags & MONITORINFOF_PRIMARY == 0
            || info.rcMonitor.left != 0
            || info.rcMonitor.top != 0
        {
            return Err(io::Error::other("primary display unavailable"));
        }
        Ok(Self {
            monitor,
            size: (info.rcMonitor.right, info.rcMonitor.bottom),
        })
    }

    fn check(self, current: Self) -> io::Result<()> {
        if current != self {
            return Err(io::Error::other("primary display changed"));
        }
        Ok(())
    }
}

// Avoid virtualized screen coordinates without changing Slint's GUI thread.
struct PhysicalPixels(DPI_AWARENESS_CONTEXT);
impl PhysicalPixels {
    fn new() -> io::Result<Self> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(previous))
    }
}
impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(self.0);
        }
    }
}

struct Duplication {
    source: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    cursor_separate: bool,
}

impl Duplication {
    fn new(primary: PrimaryDisplay) -> WinResult<Self> {
        let (width, height) = primary.size;
        // Create the D3D device on the adapter that actually drives the
        // primary display, including hybrid graphics laptops.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            for i in 0.. {
                let adapter = match factory.EnumAdapters1(i) {
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    result => result?,
                };
                for j in 0.. {
                    let output = match adapter.EnumOutputs(j) {
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        result => result?,
                    };
                    let desc = output.GetDesc()?;
                    let area = desc.DesktopCoordinates;
                    if !desc.AttachedToDesktop.as_bool() || desc.Monitor != primary.monitor {
                        continue;
                    }
                    if (area.left, area.top, area.right, area.bottom) != (0, 0, width, height) {
                        return Err(DXGI_ERROR_ACCESS_LOST.into());
                    }
                    // Rotated outputs have unrotated DXGI surfaces, while GDI
                    // supplies desktop-oriented pixels directly.
                    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                        return Err(DXGI_ERROR_UNSUPPORTED.into());
                    }
                    let mut device = None;
                    let mut context = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;
                    let device = device.ok_or(DXGI_ERROR_DEVICE_REMOVED)?;
                    let source = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
                    let config = D3D11_TEXTURE2D_DESC {
                        Width: width as u32,
                        Height: height as u32,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..Default::default()
                    };
                    let mut staging = None;
                    device.CreateTexture2D(&config, None, Some(&mut staging))?;
                    return Ok(Self {
                        source,
                        context: context.ok_or(DXGI_ERROR_DEVICE_REMOVED)?,
                        staging: staging.ok_or(DXGI_ERROR_DEVICE_REMOVED)?,
                        cursor_separate: false,
                    });
                }
            }
        }
        Err(DXGI_ERROR_UNSUPPORTED.into())
    }

    /// None means the previous desktop is still current. The first frame gets
    /// a slightly larger budget to allow the duplication stream to start.
    fn grab(&mut self, surface: &mut Surface, cached: bool) -> io::Result<Option<bool>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let timeout = if cached { 12 } else { 250 };
        let acquired = unsafe {
            self.source
                .AcquireNextFrame(timeout, &mut info, &mut resource)
        };
        if let Err(e) = acquired {
            if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            return Err(io::Error::other(e));
        }
        // Release every successful acquisition, even on a failed map/copy.
        let copied = self.copy(resource, surface);
        unsafe { self.source.ReleaseFrame() }.map_err(io::Error::other)?;
        copied?;
        // Never reconstruct masked regions. The acquired surface already
        // contains the compositor's replacement pixels for protected content.
        if info.LastMouseUpdateTime != 0 {
            self.cursor_separate = info.PointerPosition.Visible.as_bool();
        }
        Ok(Some(self.cursor_separate))
    }

    fn copy(&self, resource: Option<IDXGIResource>, surface: &mut Surface) -> io::Result<()> {
        let texture: ID3D11Texture2D = resource
            .ok_or_else(|| io::Error::other("missing DXGI frame"))?
            .cast()
            .map_err(io::Error::other)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        if desc.Width != surface.width as u32
            || desc.Height != surface.height as u32
            || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        {
            return Err(io::Error::other("unexpected desktop texture"));
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.CopyResource(&self.staging, &texture);
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(io::Error::other)?;
        }
        let row = surface.width as usize * 4;
        let pitch = mapped.RowPitch as usize;
        let valid = !mapped.pData.is_null() && pitch >= row;
        if valid {
            // The mapping is valid until Unmap. DIB rows are tightly packed at
            // 32 bpp, whereas DXGI may align rows to a larger pitch.
            for y in 0..surface.height as usize {
                unsafe {
                    ptr::copy_nonoverlapping(
                        mapped.pData.cast::<u8>().add(y * pitch),
                        surface.bits.add(y * row),
                        row,
                    );
                }
            }
        }
        unsafe {
            self.context.Unmap(&self.staging, 0);
        }
        if !valid {
            return Err(io::Error::other("invalid desktop texture pitch"));
        }
        Ok(())
    }
}

/// Shared top-down BGRA buffer, reused across frames and for drawing cursors.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    original: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl Surface {
    fn new(width: i32, height: i32) -> io::Result<Self> {
        let header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err(io::Error::last_os_error());
            }
            let mut surface = Self {
                dc,
                bitmap: HBITMAP::default(),
                original: HGDIOBJ::default(),
                bits: ptr::null_mut(),
                width,
                height,
            };
            let mut bits = ptr::null_mut();
            surface.bitmap =
                CreateDIBSection(Some(dc), &header, DIB_RGB_COLORS, &mut bits, None, 0)
                    .map_err(io::Error::other)?;
            surface.bits = bits.cast();
            surface.original = SelectObject(dc, surface.bitmap.into());
            if surface.original.is_invalid() || bits.is_null() {
                return Err(io::Error::other("could not select capture bitmap"));
            }
            Ok(surface)
        }
    }

    fn blit(&self) -> io::Result<()> {
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err(io::Error::last_os_error());
            }
            let result = BitBlt(
                self.dc,
                0,
                0,
                self.width,
                self.height,
                Some(screen),
                0,
                0,
                SRCCOPY,
            );
            let _ = ReleaseDC(None, screen);
            result.map_err(io::Error::other)
        }
    }

    fn draw_cursor(&self) {
        let mut cursor = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            if GetCursorInfo(&mut cursor).is_err() || cursor.flags != CURSOR_SHOWING {
                return;
            }
            let icon = HICON(cursor.hCursor.0);
            let mut info = ICONINFO::default();
            if GetIconInfo(icon, &mut info).is_err() {
                return;
            }
            // The cursor handle is shared, but GetIconInfo creates two owned bitmaps.
            for bitmap in [info.hbmColor, info.hbmMask] {
                if !bitmap.is_invalid() {
                    let _ = DeleteObject(bitmap.into());
                }
            }
            let _ = DrawIconEx(
                self.dc,
                cursor.ptScreenPos.x.saturating_sub(info.xHotspot as i32),
                cursor.ptScreenPos.y.saturating_sub(info.yHotspot as i32),
                icon,
                0,
                0,
                0,
                None,
                DI_NORMAL,
            );
        }
    }

    fn rgb(&self) -> io::Result<RgbImage> {
        // Finish queued GDI drawing before reading the DIB memory directly.
        if !unsafe { GdiFlush() }.as_bool() {
            return Err(io::Error::last_os_error());
        }
        let (w, h) = (self.width as u32, self.height as u32);
        let source = unsafe { slice::from_raw_parts(self.bits, w as usize * h as usize * 4) };
        let mut rgb = RgbImage::new(w, h);
        for (bgra, dst) in source
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_mut().as_chunks_mut::<3>().0)
        {
            dst.copy_from_slice(&[bgra[2], bgra[1], bgra[0]]);
        }
        let (tw, th) = target_size(w, h);
        if (tw, th) == (w, h) {
            return Ok(rgb);
        }
        Ok(resize(&rgb, tw, th, FilterType::CatmullRom))
    }
}

fn target_size(w: u32, h: u32) -> (u32, u32) {
    let area = u64::from(w) * u64::from(h);
    let scale = (MAX_PIXELS as f64 / area as f64)
        .sqrt()
        .min(8192.0 / w.max(h) as f64)
        .min(1.0);
    (
        ((w as f64 * scale) as u32).max(1),
        ((h as f64 * scale) as u32).max(1),
    )
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.original.is_invalid() {
                let _ = SelectObject(self.dc, self.original);
            }
            let _ = DeleteDC(self.dc);
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_stays_on_the_original_display() {
        // Opaque test identifiers only. No display API is called.
        let original = PrimaryDisplay {
            monitor: HMONITOR(ptr::without_provenance_mut(1)),
            size: (1920, 1080),
        };
        let switched = PrimaryDisplay {
            monitor: HMONITOR(ptr::without_provenance_mut(2)),
            ..original
        };
        let rotated = PrimaryDisplay {
            size: (1080, 1920),
            ..original
        };
        assert!(original.check(original).is_ok());
        assert!(original.check(switched).is_err());
        assert!(original.check(rotated).is_err());
    }

    #[test]
    fn scaling_respects_receiver_limits() {
        assert_eq!(target_size(1920, 1080), (1920, 1080));
        assert_eq!(target_size(7680, 4320), (3840, 2160));
        assert_eq!(target_size(4320, 7680), (2160, 3840));
        assert_eq!(target_size(16384, 500), (8192, 250));
    }
}
