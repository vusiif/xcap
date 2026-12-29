use std::{
    collections::HashMap,
    ffi::c_void,
    sync::{
        LazyLock, Mutex,
        mpsc::{RecvTimeoutError, channel},
    },
    time::{Duration, Instant},
};

use image::RgbaImage;
use scopeguard::guard;
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{E_INVALIDARG, HWND, LPARAM, WPARAM},
        Graphics::{
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_TEXTURE2D_DESC, ID3D11Device,
                ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dxgi::IDXGIDevice,
            Gdi::HMONITOR,
        },
        System::{
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
        UI::WindowsAndMessaging::{
            GW_OWNER, GetWindow, GetWindowThreadProcessId, SMTO_ABORTIFHUNG, SMTO_BLOCK,
            SendMessageTimeoutW, WM_NULL,
        },
    },
    core::Error as WindowsError,
    core::{IInspectable, Interface, Ref, factory},
};

use crate::{
    Frame,
    error::{XCapError, XCapResult},
};

use super::utils::{create_d3d_device, texture_to_frame};

pub(super) static ID3D11DEVICE: LazyLock<ID3D11Device> = LazyLock::new(|| {
    create_d3d_device(D3D11_CREATE_DEVICE_BGRA_SUPPORT).expect("Failed to create D3D11 device")
});

pub(super) static ID3D11DEVICE_CONTEXT: LazyLock<ID3D11DeviceContext> = LazyLock::new(|| unsafe {
    ID3D11DEVICE
        .GetImmediateContext()
        .expect("Failed to get D3D11 device context")
});
pub(super) static IDXGIDEVICE: LazyLock<IDXGIDevice> = LazyLock::new(|| {
    ID3D11DEVICE
        .cast::<IDXGIDevice>()
        .expect("Failed to cast D3D11 device to DXGI device")
});

pub(super) static MONITOR_GRAPHICS_CAPTURE_ITEM: LazyLock<
    Mutex<HashMap<usize, GraphicsCaptureItem>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) static WINDOW_GRAPHICS_CAPTURE_ITEM: LazyLock<
    Mutex<HashMap<usize, GraphicsCaptureItem>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn get_next_frame(
    frame_pool: Ref<'_, Direct3D11CaptureFramePool>,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> XCapResult<Frame> {
    let frame_pool = frame_pool
        .as_ref()
        .ok_or(XCapError::new("Frame pool is null"))?;
    let frame = guard(frame_pool.TryGetNextFrame()?, |val| {
        val.Close().unwrap_or_else(|error| {
            log::error!("Direct3D11CaptureFrame Close failed: {:?}", error);
        });
    });

    let surface = frame.Surface()?;

    let access = surface.cast::<IDirect3DDxgiInterfaceAccess>()?;
    let source_texture = unsafe { access.GetInterface::<ID3D11Texture2D>()? };
    let mut source_texture_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        source_texture.GetDesc(&mut source_texture_desc);
    };

    texture_to_frame(
        &ID3D11DEVICE,
        &ID3D11DEVICE_CONTEXT,
        &source_texture,
        x,
        y,
        width,
        height,
    )
}

pub(super) fn process_frame_arrival(
    frame_pool: Ref<'_, Direct3D11CaptureFramePool>,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> XCapResult<RgbaImage> {
    let frame = get_next_frame(frame_pool, x, y, width, height)?;

    RgbaImage::from_raw(frame.width, frame.height, frame.raw)
        .ok_or(XCapError::new("RgbaImage::from_raw failed"))
}

pub(super) fn wgc_capture(
    item: &GraphicsCaptureItem,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> XCapResult<RgbaImage> {
    let item_size = item.Size()?;
    let device = {
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&*IDXGIDEVICE)? };
        inspectable.cast::<IDirect3DDevice>()?
    };

    let frame_pool = guard(
        Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            item_size,
        )?,
        |val| {
            val.Close().unwrap_or_else(|error| {
                log::error!("Direct3D11CaptureFramePool Close failed: {:?}", error);
            });
        },
    );
    let (sender, receiver) = channel();

    frame_pool.FrameArrived(
        &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new({
            move |frame_pool, _| {
                let frame = process_frame_arrival(frame_pool, x, y, width, height)
                    .map_err(|_| WindowsError::empty())?;

                let _ = sender.send(frame);
                Ok(())
            }
        }),
    )?;

    let session = guard(frame_pool.CreateCaptureSession(item)?, |val| {
        val.Close().unwrap_or_else(|error| {
            log::error!("GraphicsCaptureSession Close failed: {:?}", error);
        });
    });
    // Best-effort: disable capture border and cursor.
    // SetIsBorderRequired requires Windows 11 and may fail on older builds,
    // or when the app lacks graphicsCaptureWithoutBorder capability.
    // Don't propagate errors — capture should still work with the border visible.
    if let Err(e) = session.SetIsBorderRequired(false) {
        log::debug!("SetIsBorderRequired(false) failed (non-fatal): {:?}", e);
    }
    if let Err(e) = session.SetIsCursorCaptureEnabled(false) {
        log::debug!(
            "SetIsCursorCaptureEnabled(false) failed (non-fatal): {:?}",
            e
        );
    }

    session.StartCapture()?;
    let frame = receiver.recv_timeout(Duration::from_millis(3000))?;

    Ok(frame)
}

pub(super) fn capture_monitor(
    h_monitor: HMONITOR,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> XCapResult<RgbaImage> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let mut monitor_items = MONITOR_GRAPHICS_CAPTURE_ITEM.lock()?;
    let key = h_monitor.0 as usize;
    if let Some(item) = monitor_items.get(&key) {
        wgc_capture(item, x, y, width, height)
    } else {
        let item = unsafe { interop.CreateForMonitor::<GraphicsCaptureItem>(h_monitor)? };
        monitor_items.insert(key, item.clone());
        wgc_capture(&item, x, y, width, height)
    }
}

const OWNED_WINDOW_GDI_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);
const OWNED_WINDOW_RESPONSIVENESS_TIMEOUT_MS: u32 = 500;

fn should_fallback_to_gdi_for_owned_window(hwnd: HWND, error: &WindowsError) -> bool {
    if error.code() != E_INVALIDARG {
        return false;
    }
    unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| !owner.0.is_null())
}

fn run_with_timeout<T: Send + 'static>(
    timeout: Duration,
    task: impl FnOnce() -> XCapResult<T> + Send + 'static,
) -> XCapResult<T> {
    let (sender, receiver) = channel();
    std::thread::Builder::new()
        .name("xcap-gdi-fallback".to_string())
        .spawn(move || {
            let _ = sender.send(task());
        })
        .map_err(|error| XCapError::new(format!("Failed to spawn GDI fallback thread: {error}")))?;

    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(XCapError::new(format!(
            "GDI PrintWindow fallback for owned window timed out after {timeout:?}"
        ))),
        Err(RecvTimeoutError::Disconnected) => Err(XCapError::new(
            "GDI PrintWindow fallback thread disconnected before returning an image",
        )),
    }
}

fn capture_owned_window_via_gdi(hwnd: HWND, timeout: Duration) -> XCapResult<RgbaImage> {
    let mut pid = 0;
    let owner_tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if owner_tid == 0 {
        return Err(WindowsError::from_thread().into());
    }

    let current_pid = unsafe { GetCurrentProcessId() };
    if pid == current_pid && owner_tid == unsafe { GetCurrentThreadId() } {
        return super::gdi::capture_window(hwnd);
    }

    let start = Instant::now();
    if pid != current_pid {
        let probe_timeout_ms = timeout
            .as_millis()
            .min(u128::from(OWNED_WINDOW_RESPONSIVENESS_TIMEOUT_MS))
            as u32;
        let mut response = 0usize;
        let responded = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                probe_timeout_ms,
                Some(&mut response),
            )
        };
        if responded.0 == 0 {
            return Err(XCapError::new(
                "Target owned window did not respond before GDI PrintWindow fallback",
            ));
        }
    }

    let remaining = timeout.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return Err(XCapError::new(format!(
            "GDI PrintWindow fallback for owned window timed out after {timeout:?}"
        )));
    }

    let raw_hwnd = hwnd.0 as usize;
    run_with_timeout(remaining, move || {
        super::gdi::capture_window(HWND(raw_hwnd as *mut c_void))
    })
}

pub(super) fn capture_window(
    hwnd: HWND,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> XCapResult<RgbaImage> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let mut window_items = WINDOW_GRAPHICS_CAPTURE_ITEM.lock()?;
    let key = hwnd.0 as usize;
    if let Some(item) = window_items.get(&key) {
        wgc_capture(item, x, y, width, height)
    } else {
        let item: GraphicsCaptureItem = match unsafe { interop.CreateForWindow(hwnd) } {
            Ok(item) => item,
            Err(error) if should_fallback_to_gdi_for_owned_window(hwnd, &error) => {
                drop(window_items);
                log::debug!(
                    "WGC CreateForWindow returned E_INVALIDARG for owned window {:?}; falling back to GDI PrintWindow",
                    hwnd
                );
                return capture_owned_window_via_gdi(hwnd, OWNED_WINDOW_GDI_FALLBACK_TIMEOUT);
            }
            Err(error) => return Err(error.into()),
        };
        window_items.insert(key, item.clone());
        wgc_capture(&item, x, y, width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_window_gdi_fallback_requires_e_invalidarg_and_valid_owner() {
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
            },
            core::{HRESULT, w},
        };

        let access_denied = WindowsError::from_hresult(HRESULT(0x80070005u32 as i32));
        let invalid_arg = WindowsError::from_hresult(E_INVALIDARG);

        assert!(!should_fallback_to_gdi_for_owned_window(
            HWND(std::ptr::null_mut()),
            &access_denied
        ));
        assert!(!should_fallback_to_gdi_for_owned_window(
            HWND(std::ptr::null_mut()),
            &invalid_arg
        ));

        let owner = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("xcap-test-owner"),
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                None,
                None,
            )
        }
        .expect("failed to create hidden owner window");
        let _owner_guard = guard(owner, |hwnd| {
            let _ = unsafe { DestroyWindow(hwnd) };
        });

        let owned = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("xcap-test-owned"),
                WS_POPUP,
                0,
                0,
                16,
                16,
                Some(owner),
                None,
                None,
                None,
            )
        }
        .expect("failed to create hidden owned window");
        let _owned_guard = guard(owned, |hwnd| {
            let _ = unsafe { DestroyWindow(hwnd) };
        });

        assert_eq!(unsafe { GetWindow(owned, GW_OWNER) }.ok(), Some(owner));
        assert!(should_fallback_to_gdi_for_owned_window(owned, &invalid_arg));
        assert!(!should_fallback_to_gdi_for_owned_window(
            owned,
            &access_denied
        ));
        assert!(!should_fallback_to_gdi_for_owned_window(
            owner,
            &invalid_arg
        ));
    }

    #[test]
    fn owned_window_gdi_fallback_bounds_wait_time() {
        let fast = run_with_timeout(Duration::from_secs(1), || Ok(42u32));
        assert_eq!(fast.unwrap(), 42);

        let (release_tx, release_rx) = channel::<()>();
        let started = Instant::now();
        let Err(error) = run_with_timeout(Duration::from_millis(25), move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            Ok(())
        }) else {
            panic!("expected slow fallback task to time out");
        };
        let elapsed = started.elapsed();
        let _ = release_tx.send(());

        assert!(error.to_string().contains("timed out"));
        assert!(
            elapsed < Duration::from_secs(1),
            "fallback wait was not bounded: {elapsed:?}"
        );
    }
}
