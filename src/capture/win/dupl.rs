//! DXGI Desktop Duplication: whole-monitor capture without the yellow border
//! that Windows.Graphics.Capture draws on Windows 10 (where that border can't
//! be turned off).
//!
//! Frames arrive as GPU textures, like WGC. Unlike WGC the mouse cursor is
//! not part of the image: Windows reports its shape and position separately,
//! and `draw_cursor` paints it into our copy of the frame.

use super::qpc_us;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::core::{Error, HRESULT, Interface, Result};

/// A frame (or cursor-only change) from the duplication. Call
/// `Duplicator::release` once done with `tex`.
pub(super) struct Acquired {
    pub tex: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// Capture time, µs on the QueryPerformanceCounter clock.
    pub pts_us: i64,
}

struct Pointer {
    visible: bool,
    x: i32,
    y: i32,
    shape: Vec<u8>,
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
}

pub(super) struct Duplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    dupl: Option<IDXGIOutputDuplication>,
    holding: bool,
    /// Since when the duplication is gone (mode change, secure desktop).
    lost_since: Option<Instant>,
    next_retry: Instant,
    pointer: Pointer,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    qpc_freq: i64,
}

/// A D3D11 device on the GPU that drives `monitor`, plus the duplication.
/// Duplication only works on that GPU (on laptops with two GPUs the built-in
/// screen usually belongs to the integrated one).
pub(super) fn open(monitor: HMONITOR) -> Result<(Duplicator, ID3D11Device, ID3D11DeviceContext)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut found = None;
    'adapters: for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        for j in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(j) }) else { break };
            let desc = unsafe { output.GetDesc()? };
            if desc.Monitor == monitor {
                found = Some((adapter, output, desc));
                break 'adapters;
            }
        }
    }
    let (adapter, output, desc) = found.ok_or_else(|| Error::new(HRESULT(-1), "monitor not found on any GPU"))?;
    // Rotated (portrait) monitors deliver a sideways image; leave them to WGC.
    if !matches!(desc.Rotation, DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED) {
        return Err(Error::new(HRESULT(-1), "rotated monitor"));
    }

    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device: ID3D11Device = device.unwrap();
    let context = context.unwrap();
    // Media Foundation uses the device from its own threads too.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    let output: IDXGIOutput1 = output.cast()?;
    let dupl = duplicate(&output, &device)?;
    let mut qpc_freq = 0i64;
    unsafe {
        let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut qpc_freq);
    }
    let d = Duplicator {
        device: device.clone(),
        context: context.clone(),
        output,
        dupl: Some(dupl),
        holding: false,
        lost_since: None,
        next_retry: Instant::now(),
        pointer: Pointer { visible: false, x: 0, y: 0, shape: Vec::new(), info: Default::default() },
        staging: None,
        qpc_freq: qpc_freq.max(1),
    };
    Ok((d, device, context))
}

fn duplicate(output: &IDXGIOutput1, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    // DuplicateOutput1 (Windows 10 1703+) also works on HDR / high bit depth
    // screens: Windows converts to 8-bit BGRA for us. The old call fails there.
    if let Ok(o5) = output.cast::<IDXGIOutput5>()
        && let Ok(d) = unsafe { o5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) }
    {
        return Ok(d);
    }
    unsafe { output.DuplicateOutput(device) }
}

impl Duplicator {
    /// Waits up to `wait` for the screen or the cursor to change.
    /// Ok(None): nothing changed, or the duplication is being re-created.
    /// Err: it can't be recovered (the caller falls back to WGC).
    pub fn acquire(&mut self, wait: Duration) -> Result<Option<Acquired>> {
        self.release();
        let Some(dupl) = self.dupl.clone() else {
            self.recreate(wait)?;
            return Ok(None);
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        let ms = wait.as_millis().min(u32::MAX as u128) as u32;
        match unsafe { dupl.AcquireNextFrame(ms, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // Resolution change, UAC prompt, lock screen, fullscreen
                // game switching modes: start over.
                self.dupl = None;
                self.lost_since.get_or_insert_with(Instant::now);
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        self.holding = true;

        if info.LastMouseUpdateTime != 0 {
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
            self.pointer.x = info.PointerPosition.Position.x;
            self.pointer.y = info.PointerPosition.Position.y;
        }
        if info.PointerShapeBufferSize > 0 {
            let mut buf = vec![0u8; info.PointerShapeBufferSize as usize];
            let mut needed = 0u32;
            let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            if unsafe {
                dupl.GetFramePointerShape(buf.len() as u32, buf.as_mut_ptr() as *mut _, &mut needed, &mut shape)
            }
            .is_ok()
            {
                self.pointer.shape = buf;
                self.pointer.info = shape;
            }
        }
        if info.LastPresentTime == 0 && info.LastMouseUpdateTime == 0 {
            self.release();
            return Ok(None);
        }
        let Some(res) = res else {
            self.release();
            return Ok(None);
        };
        let tex: ID3D11Texture2D = res.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let pts_us = if info.LastPresentTime != 0 {
            (info.LastPresentTime as i128 * 1_000_000 / self.qpc_freq as i128) as i64
        } else {
            qpc_us() // only the cursor moved
        };
        Ok(Some(Acquired { tex, width: desc.Width, height: desc.Height, pts_us }))
    }

    /// Gives the frame back to Windows (call after copying it).
    pub fn release(&mut self) {
        if self.holding {
            if let Some(d) = &self.dupl {
                unsafe {
                    let _ = d.ReleaseFrame();
                }
            }
            self.holding = false;
        }
    }

    fn recreate(&mut self, wait: Duration) -> Result<()> {
        if Instant::now() < self.next_retry {
            std::thread::sleep(wait.min(self.next_retry - Instant::now()));
            return Ok(());
        }
        match duplicate(&self.output, &self.device) {
            Ok(d) => {
                let desc = unsafe { d.GetDesc() };
                if !matches!(desc.Rotation, DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED) {
                    return Err(Error::new(HRESULT(-1), "monitor was rotated"));
                }
                self.dupl = Some(d);
                self.lost_since = None;
            }
            // Secure desktop (UAC prompt, lock screen): can last as long as
            // the user takes, keep waiting with the last picture on screen.
            Err(e) if e.code() == E_ACCESSDENIED => {}
            Err(e) => {
                if self.lost_since.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) {
                    return Err(e);
                }
            }
        }
        self.next_retry = Instant::now() + Duration::from_millis(200);
        Ok(())
    }

    /// Paints the cursor onto `dst` (a copy of `src`, the desktop image),
    /// using the pixels under it from `src` for the inverting cursor types.
    pub fn draw_cursor(&mut self, dst: &ID3D11Texture2D, src: &ID3D11Texture2D, w: u32, h: u32) -> Result<()> {
        let p = &self.pointer;
        if !p.visible || p.shape.is_empty() {
            return Ok(());
        }
        let info = p.info;
        let mono = info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let (cw, ch) = (info.Width as i32, if mono { info.Height as i32 / 2 } else { info.Height as i32 });
        // Visible part of the cursor rectangle.
        let (x0, y0) = (p.x.max(0), p.y.max(0));
        let (x1, y1) = ((p.x + cw).min(w as i32), (p.y + ch).min(h as i32));
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let (rw, rh) = ((x1 - x0) as u32, (y1 - y0) as u32);
        let (sx, sy) = ((x0 - p.x) as usize, (y0 - p.y) as usize); // offset into the shape

        // Read the desktop pixels under the cursor.
        if self.staging.as_ref().is_none_or(|s| s.1 < rw || s.2 < rh) {
            let (sw, sh) = (rw.max(64), rh.max(64));
            let desc = D3D11_TEXTURE2D_DESC {
                Width: sw,
                Height: sh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut t))? };
            self.staging = Some((t.unwrap(), sw, sh));
        }
        let staging = self.staging.as_ref().unwrap().0.clone();
        let region = D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: x1 as u32, bottom: y1 as u32, back: 1 };
        let mut px = vec![0u32; (rw * rh) as usize];
        unsafe {
            self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, src, 0, Some(&region));
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            for row in 0..rh as usize {
                let line = (map.pData as *const u8).add(row * map.RowPitch as usize) as *const u32;
                std::ptr::copy_nonoverlapping(line, px.as_mut_ptr().add(row * rw as usize), rw as usize);
            }
            self.context.Unmap(&staging, 0);
        }

        let shape = &p.shape;
        let pitch = info.Pitch as usize;
        let rd32 = |x: usize, y: usize| -> u32 {
            let i = y * pitch + x * 4;
            u32::from_le_bytes([shape[i], shape[i + 1], shape[i + 2], shape[i + 3]])
        };
        for y in 0..rh as usize {
            for x in 0..rw as usize {
                let (cx, cy) = (sx + x, sy + y);
                let d = &mut px[y * rw as usize + x];
                if mono {
                    // 1 bit per pixel: AND mask, then XOR mask below it.
                    let bit = 0x80u8 >> (cx % 8);
                    let and = shape[cy * pitch + cx / 8] & bit != 0;
                    let xor = shape[(cy + ch as usize) * pitch + cx / 8] & bit != 0;
                    let mut v = if and { *d } else { 0 };
                    if xor {
                        v ^= 0x00ff_ffff;
                    }
                    *d = v | 0xff00_0000;
                } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                    // Alpha byte is a mask: 0 = replace, 0xff = XOR.
                    let c = rd32(cx, cy);
                    *d = if c >> 24 == 0 { c } else { *d ^ c } | 0xff00_0000;
                } else {
                    // Colour cursor with straight alpha.
                    let c = rd32(cx, cy);
                    let a = c >> 24;
                    if a == 0 {
                        continue;
                    }
                    let mix = |s: u32, t: u32| (s * a + t * (255 - a)) / 255;
                    let ch_ = |v: u32, sh: u32| (v >> sh) & 0xff;
                    *d = 0xff00_0000
                        | mix(ch_(c, 16), ch_(*d, 16)) << 16
                        | mix(ch_(c, 8), ch_(*d, 8)) << 8
                        | mix(ch_(c, 0), ch_(*d, 0));
                }
            }
        }
        unsafe {
            self.context.UpdateSubresource(dst, 0, Some(&region), px.as_ptr() as *const _, rw * 4, 0);
        }
        Ok(())
    }
}

impl Drop for Duplicator {
    fn drop(&mut self) {
        self.release();
    }
}
