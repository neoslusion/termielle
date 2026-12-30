//! The blurred wallpaper behind one see-through app window.

use termielle_platform::win_util::mark_shell_overlay;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    CompositionBitmapInterpolationMode, CompositionRoundedRectangleGeometry, CompositionStretch,
    ContainerVisual,
};
use windows::Win32::Foundation::{E_FAIL, HINSTANCE, HWND, RECT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GW_HWNDNEXT, GetWindow, RegisterClassW, SW_HIDE,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Interface, PCWSTR, Result, w};
use windows_numerics::{Vector2, Vector3};

use crate::panel::{WALLPAPER_BACKDROPS, WALLPAPER_GEN, current_gfx, edge_glow_wndproc};

const CLASS: PCWSTR = w!("TermielleWindowBackdrop");

/// Shows the part of the blurred wallpapers ([`crate::set_wallpaper_backdrop`])
/// that lies behind a window. The compositor stretches the small pictures, so a
/// layer holds no pixels of its own and moving it draws nothing.
pub struct WindowBackdrop {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    /// All monitors' wallpapers, in screen coordinates.
    screens: ContainerVisual,
    shape: CompositionRoundedRectangleGeometry,
    pictures: Option<u64>,
    shown: Option<(RECT, f32)>,
}

impl Drop for WindowBackdrop {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl WindowBackdrop {
    pub fn new() -> Result<Self> {
        let gfx = current_gfx().ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let hwnd = unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(edge_glow_wndproc),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            CreateWindowExW(
                WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )?
        };
        mark_shell_overlay(hwnd);
        let build = || {
            let c = &gfx.compositor;
            let target = unsafe {
                c.cast::<ICompositorDesktopInterop>()?
                    .CreateDesktopWindowTarget(hwnd, false)?
            };
            let root = c.CreateContainerVisual()?;
            target.SetRoot(&root)?;
            let screens = c.CreateContainerVisual()?;
            root.Children()?.InsertAtTop(&screens)?;
            let shape = c.CreateRoundedRectangleGeometry()?;
            root.SetClip(&c.CreateGeometricClipWithGeometry(&shape)?)?;
            Ok((target, screens, shape))
        };
        match build() {
            Ok((target, screens, shape)) => Ok(Self {
                hwnd,
                _target: target,
                screens,
                shape,
                pictures: None,
                shown: None,
            }),
            Err(error) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                Err(error)
            }
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Covers `place` on screen, right under the window `above`. `radius` is
    /// in device pixels.
    pub fn show(&mut self, place: RECT, radius: f32, above: HWND) -> Result<()> {
        self.load_pictures()?;
        let stacked = unsafe { GetWindow(above, GW_HWNDNEXT) }.ok() == Some(self.hwnd);
        if stacked && self.shown == Some((place, radius)) {
            return Ok(());
        }
        let size = (place.right - place.left, place.bottom - place.top);
        self.screens.SetOffset(Vector3 {
            X: -place.left as f32,
            Y: -place.top as f32,
            Z: 0.0,
        })?;
        self.shape.SetSize(Vector2 {
            X: size.0 as f32,
            Y: size.1 as f32,
        })?;
        self.shape.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })?;
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(above),
                place.left,
                place.top,
                size.0,
                size.1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
        }
        self.shown = Some((place, radius));
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.shown.take().is_some() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    fn load_pictures(&mut self) -> Result<()> {
        let now = WALLPAPER_GEN.get();
        if self.pictures == Some(now) {
            return Ok(());
        }
        let gfx = current_gfx().ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let children = self.screens.Children()?;
        children.RemoveAll()?;
        WALLPAPER_BACKDROPS.with_borrow(|all| -> Result<()> {
            for (monitor, _, _, surface) in all {
                let brush = gfx.compositor.CreateSurfaceBrushWithSurface(surface)?;
                brush.SetStretch(CompositionStretch::Fill)?;
                brush.SetBitmapInterpolationMode(CompositionBitmapInterpolationMode::Linear)?;
                let picture = gfx.compositor.CreateSpriteVisual()?;
                picture.SetBrush(&brush)?;
                picture.SetOffset(Vector3 {
                    X: monitor.left as f32,
                    Y: monitor.top as f32,
                    Z: 0.0,
                })?;
                picture.SetSize(Vector2 {
                    X: (monitor.right - monitor.left) as f32,
                    Y: (monitor.bottom - monitor.top) as f32,
                })?;
                children.InsertAtTop(&picture)?;
            }
            Ok(())
        })?;
        self.pictures = Some(now);
        Ok(())
    }
}
