//! `Windows.UI.Composition` live GPU blur and native-Hz spring animations for
//! Caelestia slide-in panels (adapted from Smooth's `crates/compose`).
//!
//! Direct2D renders panel content into a `CompositionDrawingSurface` on WARP
//! (avoiding ~80 MB of hardware-driver overhead while keeping blur, clipping,
//! opacity, and spring motion entirely on the GPU inside DWM).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Foundation::{IPropertyValue, IReference, PropertyValue, Size, TimeSpan};
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Graphics::Effects::{
    IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
};
use windows::System::DispatcherQueueController;
use windows::UI::Color as UiColor;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    AnimationDelayBehavior, AnimationIterationBehavior, CompositionBitmapInterpolationMode,
    CompositionDrawingSurface, CompositionEffectSourceParameter, CompositionGeometricClip,
    CompositionNineGridBrush, CompositionPropertySet, CompositionRoundedRectangleGeometry,
    CompositionSpriteShape, CompositionStretch, CompositionSurfaceBrush, Compositor,
    ContainerVisual, CubicBezierEasingFunction, ExpressionAnimation, ShapeVisual, SpriteVisual,
    Visual,
};
use windows::Win32::Foundation::{
    E_INVALIDARG, HANDLE, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1Saturation, D2D1_BITMAP_PROPERTIES1, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext,
    ID2D1Factory1,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIDevice3};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::WinRT::Composition::{
    ICompositionDrawingSurfaceInterop, ICompositionGraphicsDeviceInterop,
    ICompositorDesktopInterop, ICompositorInterop,
};
use windows::Win32::System::WinRT::Graphics::Direct2D::{
    GRAPHICS_EFFECT_PROPERTY_MAPPING, IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl,
};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
    RO_INIT_SINGLETHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetPropW, GetWindowRect, HTTRANSPARENT,
    RegisterClassW, RemovePropW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetPropW, SetWindowPos, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, GUID, HSTRING, Interface, PCWSTR, Result, h, w};
use windows_numerics::{Vector2, Vector3};

use crate::FrameBuffer;
use crate::text_layer::{TextLayer, TextStrip, arrive, detach};
use termielle_motion::{Animated, DrawerAnimator, Spring, animations_enabled, current_motion};
use termielle_platform::win_util::{mark_shell_overlay, trim_process_heap};

/// Appearance inputs supplied by the host shell for compositor backdrops and rims.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackdropLook {
    pub enabled: bool,
    pub dark: bool,
    pub solid_fallback_bgra: [u8; 4],
}

impl Default for BackdropLook {
    fn default() -> Self {
        Self {
            enabled: false,
            dark: true,
            solid_fallback_bgra: [30, 30, 36, 255],
        }
    }
}

/// Updates the active backdrop look for composed panels on this thread.
pub fn set_backdrop_look(look: BackdropLook) {
    BACKDROP_LOOK.set(look);
}

/// Starting/ending scale for edge-anchored pop-in and pop-out animations.
const SCALE_CLOSED: f32 = 0.94;
/// Tactile scale target when pressed down (Smooth's `Glass::press`).
const SCALE_PRESSED: f32 = 0.955;
/// Ambient glow fades. Both outlast the caller's 120 ms audio sample, so the
/// glow is still moving when the next level arrives and never rests between two.
const GLOW_RISE: Duration = Duration::from_millis(150);
const GLOW_FALL: Duration = Duration::from_millis(400);
const EDGE_GLOW_CLASS: PCWSTR = w!("TermielleEdgeTouchGlow");
const FOCUS_GLIDE_CLASS: PCWSTR = w!("TermielleFocusGlide");
const SHADOW_PAD_PROP: PCWSTR = w!("TermielleShadowPad");

/// Returns the transparent outer drop-shadow margin (physical px) around `hwnd`.
pub fn shadow_inset(hwnd: HWND) -> i32 {
    if hwnd.0.is_null() {
        return 0;
    }
    unsafe { GetPropW(hwnd, SHADOW_PAD_PROP).0 as isize as i32 }.max(0)
}

/// Returns `Some(HTTRANSPARENT)` when screen-space `lparam` lies inside the
/// transparent outer shadow margin rather than the panel's content rect.
pub fn hit_test_shadow(hwnd: HWND, lparam: LPARAM) -> Option<LRESULT> {
    let pad = shadow_inset(hwnd);
    if pad <= 0 {
        return None;
    }
    let sx = i32::from(lparam.0 as u16 as i16);
    let sy = i32::from((lparam.0 >> 16) as u16 as i16);
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &raw mut r) }.is_err() {
        return None;
    }
    let inside =
        sx >= r.left + pad && sx < r.right - pad && sy >= r.top + pad && sy < r.bottom - pad;
    (!inside).then_some(LRESULT(HTTRANSPARENT as isize))
}

/// Extracts client-relative `(x, y)` coordinates from a mouse `lparam`,
/// shifted into content space (subtracting the outer shadow margin).
pub fn content_xy(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
    let pad = shadow_inset(hwnd);
    let x = i32::from(lparam.0 as u16 as i16) - pad;
    let y = i32::from((lparam.0 >> 16) as u16 as i16) - pad;
    (x, y)
}

/// Uploads a blurred monitor wallpaper for frosted-glass fallback when Windows
/// Transparency Effects (`EnableTransparency`) is disabled.
pub fn set_wallpaper_backdrop(monitor: RECT, frame: &FrameBuffer) {
    let Some(gfx) = current_gfx() else {
        return;
    };
    let w = frame.width as i32;
    let h = frame.height as i32;
    if w <= 0 || h <= 0 || frame.pixels_pbgra.len() != (w as usize * h as usize * 4) {
        return;
    }
    let Ok(surface) = gfx.surfaces.CreateDrawingSurface(
        Size {
            Width: w as f32,
            Height: h as f32,
        },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    ) else {
        return;
    };
    if upload_surface_pixels(&surface, w, h, &frame.pixels_pbgra).is_err() {
        return;
    }
    WALLPAPER_BACKDROPS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|(m, ..)| *m != monitor);
        list.push((monitor, w, h, surface));
    });
    WALLPAPER_GEN.with(|g| g.set(g.get().wrapping_add(1)));
}

/// Clears cached GPU wallpaper backdrops (for example on theme/wallpaper change).
pub fn clear_wallpaper_backdrops() {
    WALLPAPER_BACKDROPS.with(|slot| slot.borrow_mut().clear());
    WALLPAPER_GEN.with(|g| g.set(g.get().wrapping_add(1)));
}

type ShadowBrushEntry = (
    (u32, bool),
    CompositionNineGridBrush,
    CompositionDrawingSurface,
);

thread_local! {
    static COMPOSE_GFX: RefCell<Option<Rc<ComposeGfx>>> = const { RefCell::new(None) };
    static BACKDROP_LOOK: Cell<BackdropLook> = const { Cell::new(BackdropLook {
        enabled: false,
        dark: true,
        solid_fallback_bgra: [30, 30, 36, 255],
    }) };
    pub(crate) static WALLPAPER_BACKDROPS: RefCell<Vec<(RECT, i32, i32, CompositionDrawingSurface)>> =
        const { RefCell::new(Vec::new()) };
    pub(crate) static WALLPAPER_GEN: Cell<u64> = const { Cell::new(0) };
    static SHADOW_BRUSHES: RefCell<Vec<ShadowBrushEntry>> = const { RefCell::new(Vec::new()) };
}

/// Keeps the WinRT STA apartment, `DispatcherQueueController`, and shared
/// composition graphics device alive for the Caelestia shell thread.
///
/// Must be declared **last** in `Shell` so every `ComposedPanel` drops before
/// the thread-local device and dispatcher queue are torn down.
pub struct ComposeThreadGuard {
    _apartment: ApartmentKind,
    _queue: Option<DispatcherQueueController>,
    init_error: Option<windows::core::Error>,
}

enum ApartmentKind {
    WinRt(termielle_platform::apartment::Apartment),
    Com(bool),
    None,
}

impl Drop for ApartmentKind {
    fn drop(&mut self) {
        if let Self::Com(true) = self {
            unsafe { CoUninitialize() };
        }
    }
}

impl Default for ComposeThreadGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ComposeThreadGuard {
    pub fn new() -> Self {
        let apartment = match termielle_platform::apartment::Apartment::new(RO_INIT_SINGLETHREADED)
        {
            Ok(a) => ApartmentKind::WinRt(a),
            Err(_) => {
                let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                if hr.is_ok() {
                    ApartmentKind::Com(true)
                } else {
                    ApartmentKind::None
                }
            }
        };
        let queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })
        };
        let started = match &queue {
            Ok(_) => ComposeGfx::new(),
            Err(error) => Err(error.clone()),
        };
        let init_error = match started {
            Ok(gfx) => {
                COMPOSE_GFX.with(|slot| *slot.borrow_mut() = Some(gfx));
                None
            }
            Err(error) => Some(error),
        };
        Self {
            _apartment: apartment,
            _queue: queue.ok(),
            init_error,
        }
    }

    /// Why composition is not available on this thread, if it is not.
    pub fn init_error(&self) -> Option<&windows::core::Error> {
        self.init_error.as_ref()
    }
}

impl Drop for ComposeThreadGuard {
    fn drop(&mut self) {
        SHADOW_BRUSHES.with(|slot| slot.borrow_mut().clear());
        WALLPAPER_BACKDROPS.with(|slot| slot.borrow_mut().clear());
        COMPOSE_GFX.with(|slot| *slot.borrow_mut() = None);
    }
}

pub fn is_available() -> bool {
    COMPOSE_GFX.with(|slot| slot.borrow().is_some())
}

pub(crate) fn current_gfx() -> Option<Rc<ComposeGfx>> {
    COMPOSE_GFX.with(|slot| slot.borrow().clone())
}

/// Marks a `WS_EX_NOREDIRECTIONBITMAP` popup window for DWM live host backdrop,
/// excludes it from Alt+Tab / Win+Tab Peek, and prevents Do Not Disturb triggers.
pub fn configure_composed_window(hwnd: HWND) {
    mark_shell_overlay(hwnd);
    unsafe {
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&raw const on).cast(),
            size_of::<BOOL>() as u32,
        );
    }
}

/// WARP-first D3D11 + Direct2D device paired with the thread's `Compositor`.
pub(crate) struct ComposeGfx {
    pub(crate) compositor: Compositor,
    factory: ID2D1Factory1,
    d3d: RefCell<ID3D11Device>,
    device: RefCell<ID2D1Device>,
    pub(crate) surfaces: windows::UI::Composition::CompositionGraphicsDevice,
}

fn create_d3d_device() -> Result<ID3D11Device> {
    unsafe {
        let mut dev = None;
        let mut last = windows::core::Error::empty();
        for kind in [D3D_DRIVER_TYPE_WARP, D3D_DRIVER_TYPE_HARDWARE] {
            match D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            ) {
                Ok(()) => break,
                Err(e) => last = e,
            }
        }
        dev.ok_or(last)
    }
}

impl ComposeGfx {
    fn new() -> Result<Rc<Self>> {
        unsafe {
            let compositor = Compositor::new()?;
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d3d = create_d3d_device()?;
            let device = factory.CreateDevice(&d3d.cast::<IDXGIDevice>()?)?;
            let surfaces = compositor
                .cast::<ICompositorInterop>()?
                .CreateGraphicsDevice(&device)?;
            Ok(Rc::new(Self {
                compositor,
                factory,
                d3d: RefCell::new(d3d),
                device: RefCell::new(device),
                surfaces,
            }))
        }
    }

    fn recover(&self) -> bool {
        unsafe {
            if self.d3d.borrow().GetDeviceRemovedReason().is_ok() {
                return false;
            }
            let rebuilt = (|| -> Result<()> {
                let d3d = create_d3d_device()?;
                let device = self.factory.CreateDevice(&d3d.cast::<IDXGIDevice>()?)?;
                self.surfaces
                    .cast::<ICompositionGraphicsDeviceInterop>()?
                    .SetRenderingDevice(&device)?;
                *self.d3d.borrow_mut() = d3d;
                *self.device.borrow_mut() = device;
                Ok(())
            })();
            rebuilt.is_ok()
        }
    }

    fn trim(&self) {
        unsafe {
            self.device.borrow().ClearResources(0);
            if let Ok(dxgi) = self.d3d.borrow().cast::<IDXGIDevice3>() {
                dxgi.Trim();
            }
        }
    }
}

/// Minimal Direct2D saturation effect node for `CompositionEffectFactory`.
#[windows_core::implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct SaturationEffect {
    amount: f32,
    source: IGraphicsEffectSource,
}

impl SaturationEffect {
    fn create(source: IGraphicsEffectSource, amount: f32) -> IGraphicsEffect {
        Self { amount, source }.into()
    }
}

impl IGraphicsEffect_Impl for SaturationEffect_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(HSTRING::new())
    }
    fn SetName(&self, _: &HSTRING) -> Result<()> {
        Ok(())
    }
}

impl IGraphicsEffectSource_Impl for SaturationEffect_Impl {}

impl IGraphicsEffectD2D1Interop_Impl for SaturationEffect_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(CLSID_D2D1Saturation)
    }
    fn GetNamedPropertyMapping(
        &self,
        _: &PCWSTR,
        _: *mut u32,
        _: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        Err(E_INVALIDARG.into())
    }
    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(1)
    }
    fn GetProperty(&self, i: u32) -> Result<IPropertyValue> {
        if i == 0 {
            PropertyValue::CreateSingle(self.amount)?.cast()
        } else {
            Err(E_INVALIDARG.into())
        }
    }
    fn GetSource(&self, _: u32) -> Result<IGraphicsEffectSource> {
        Ok(self.source.clone())
    }
    fn GetSourceCount(&self) -> Result<u32> {
        Ok(1)
    }
}

/// GPU-driven gliding rounded highlight (`ShapeVisual`), adapted from Smooth's
/// `parts::Frame`. Springs smoothly between items at native monitor Hz.
struct HighlightVisual {
    visual: ShapeVisual,
    geo: CompositionRoundedRectangleGeometry,
    shape: CompositionSpriteShape,
    at: Option<(f32, f32, f32, f32)>,
    colors: Option<([u8; 4], [u8; 4], f32)>,
    stroke_px: f32,
    radius_px: f32,
    squeezed_px: f32,
}

/// Parameters for a zero-CPU GPU scrolling marquee strip (`parts::Marquee`).
pub struct MarqueeSpec<'a> {
    /// The [`TextStrip`] slot this text takes the place of.
    pub slot: &'static str,
    /// Visible slot in physical pixels `(x, y, w, h)`.
    pub rect: (f32, f32, f32, f32),
    /// Horizontal repeat stride in physical pixels (text width + gap).
    pub stride_px: f32,
    /// Pre-rendered premultiplied BGRA strip holding two side-by-side copies.
    pub strip: &'a FrameBuffer,
    /// Soft fade width in physical pixels at the left and right edges.
    pub soft_px: f32,
    /// Stable content key so unchanged text keeps scrolling without resetting.
    pub content_key: u64,
}

struct MarqueeVisual {
    slot: &'static str,
    visual: SpriteVisual,
    _surface: CompositionDrawingSurface,
    key: (i32, i32, i32, i32, i32, u64),
}

/// All frames of one clip, stacked top-to-bottom in a single surface.
pub struct FlipbookSpec<'a> {
    /// Top-left in physical pixels relative to the panel's content visual.
    pub pos: (i32, i32),
    /// Frames of the clip, all the same size.
    pub frames: Box<dyn Iterator<Item = &'a FrameBuffer> + 'a>,
    /// Names the clip and its size; the uploaded strip is kept while it is unchanged.
    pub key: u64,
    /// Frame to show.
    pub index: usize,
}

struct FlipbookVisual {
    visual: SpriteVisual,
    brush: CompositionSurfaceBrush,
    _surface: CompositionDrawingSurface,
    pos: (i32, i32),
    frame_h: i32,
    count: usize,
    index: usize,
    key: u64,
}

/// Size and corner radius of an island shape, in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShapeSize {
    pub w: f32,
    pub h: f32,
    pub r: f32,
}

impl ShapeSize {
    /// Whether `to` fits inside this shape and is smaller than it.
    fn shrinks_to(self, to: Self) -> bool {
        const EPS: f32 = 0.5;
        to.w <= self.w + EPS && to.h <= self.h + EPS && (to.w < self.w - EPS || to.h < self.h - EPS)
    }

    /// The attached shape without its concave corners, as a clip at the top
    /// centre of a picture: `x, y, w, h, r, r`. The rounded top lies above the
    /// picture, so the edge at the bar stays square.
    fn clip_in(self, picture_w: f32, fillet: f32) -> [f32; 6] {
        let Self { w, h, r } = self;
        let x = (picture_w - w) * 0.5 + fillet;
        [x, -r, w - 2.0 * fillet, h + r, r, r]
    }
}

/// Window size that holds the shape at its `cur`rent size around a new picture,
/// wider by whole pixels on both sides so the picture stays sharp.
fn shrink_canvas(cur: ShapeSize, new: (i32, i32)) -> (i32, i32) {
    let side = ((cur.w - new.0 as f32) * 0.5).max(0.0).ceil() as i32;
    (new.0 + 2 * side, new.1.max(cur.h.ceil() as i32))
}

/// Expression-linked GPU morph state for floating pills (adapted from Smooth's
/// `Glass` property set). Springs `(w, h, r)` inside DWM with zero CPU frames.
struct PillMorph {
    props: CompositionPropertySet,
    w: Animated,
    h: Animated,
    r: Animated,
    settle_deadline: Option<Instant>,
}

/// Size of the island attached to the bar while it springs, in pixels, so an
/// interrupted change goes on from where it is and as fast as it moves. The
/// width includes the concave corner on each side.
struct AttachedMorph {
    w: Animated,
    h: Animated,
    r: Animated,
    origin: (i32, i32),
}

impl AttachedMorph {
    fn moving(&self, now: Instant) -> bool {
        !(self.w.settled(now) && self.h.settled(now) && self.r.settled(now))
    }
}

/// The attached island's bigger picture, kept below the new one while its shape
/// shrinks to it.
struct ShrinkTail {
    visual: SpriteVisual,
    clip: CompositionRoundedRectangleGeometry,
    width: f32,
    deadline: Instant,
}

/// Visual tree hosting one Caelestia slide-in panel on `Windows.UI.Composition`.
pub struct ComposedPanel {
    gfx: Rc<ComposeGfx>,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    ambient_glow: SpriteVisual,
    ambient_glow_color: Option<[u8; 4]>,
    ambient_glow_visible: bool,
    ambient_glow_size: Option<(f32, f32)>,
    ambient_glow_opacity: f32,
    shadow: SpriteVisual,
    body: ContainerVisual,
    clip_geo: CompositionRoundedRectangleGeometry,
    backdrop: SpriteVisual,
    tint: SpriteVisual,
    content: SpriteVisual,
    brush: CompositionSurfaceBrush,
    surface: Option<CompositionDrawingSurface>,
    surface_size: (i32, i32),
    backdrop_key: Option<(bool, bool, [u8; 4], u64, i32, i32)>,
    wallpaper_mode: bool,
    synced_gen: u64,
    close_deadline: Option<Instant>,
    last_window_rect: Option<RECT>,
    shadow_enabled: bool,
    shadow_pad: i32,
    shadow_cache_key: Option<(u32, bool)>,
    /// Optional explicit scale/pop-in anchor (in physical pixels relative to top-left).
    anchor_override: Option<(f32, f32)>,
    /// Holds `root` still, so a full slide is cut off at the screen's frame.
    stage: ContainerVisual,
    /// Set when the panel slides out from the frame above it: the gap between
    /// the two, in dp.
    slide_from_frame: Option<f32>,
    /// Specular 1 px top-lit glass hairline rim (visible on rounded floating panels).
    rim: ShapeVisual,
    rim_geo: CompositionRoundedRectangleGeometry,
    rim_shape: CompositionSpriteShape,
    rim_dark: Option<bool>,
    highlight: Option<HighlightVisual>,
    /// Last click-bloom visual; replaced on each click so visuals never accumulate.
    bloom: Option<ContainerVisual>,
    /// Zero-CPU DWM blinking text caret (`SpriteVisual` + infinite step animation).
    caret: Option<(SpriteVisual, [u8; 4])>,
    /// Zero-CPU DWM scrolling marquee with soft left/right mask edges.
    marquee: Option<MarqueeVisual>,
    texts: TextLayer,
    /// Character frames uploaded once as a vertical strip over `content`.
    flipbook: Option<FlipbookVisual>,
    pressed: bool,
    pill_morph: Option<PillMorph>,
    attached_morph: Option<AttachedMorph>,
    shrink_tail: Option<ShrinkTail>,
}

impl ComposedPanel {
    pub fn new(hwnd: HWND) -> Result<Self> {
        let gfx = current_gfx()
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let c = &gfx.compositor;
        let target = unsafe {
            c.cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        let root = c.CreateContainerVisual()?;
        root.SetIsVisible(false)?;
        let stage = c.CreateContainerVisual()?;
        stage.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        stage.Children()?.InsertAtTop(&root)?;
        target.SetRoot(&stage)?;

        let ambient_glow = c.CreateSpriteVisual()?;
        ambient_glow.SetOpacity(0.0)?;
        ambient_glow.SetIsVisible(false)?;
        root.Children()?.InsertAtTop(&ambient_glow)?;

        let shadow = c.CreateSpriteVisual()?;
        shadow.SetIsVisible(false)?;
        root.Children()?.InsertAtTop(&shadow)?;

        let body = c.CreateContainerVisual()?;
        let clip_geo = c.CreateRoundedRectangleGeometry()?;
        let clip: CompositionGeometricClip = c.CreateGeometricClipWithGeometry(&clip_geo)?;
        body.SetClip(&clip)?;
        root.Children()?.InsertAtTop(&body)?;

        let backdrop = c.CreateSpriteVisual()?;
        backdrop.SetIsVisible(false)?;
        body.Children()?.InsertAtTop(&backdrop)?;

        let tint = c.CreateSpriteVisual()?;
        tint.SetIsVisible(false)?;
        body.Children()?.InsertAtTop(&tint)?;

        let content = c.CreateSpriteVisual()?;
        let brush = c.CreateSurfaceBrush()?;
        brush.SetStretch(CompositionStretch::None)?;
        brush.SetHorizontalAlignmentRatio(0.0)?;
        brush.SetVerticalAlignmentRatio(0.0)?;
        content.SetBrush(&brush)?;
        body.Children()?.InsertAtTop(&content)?;

        let rim = c.CreateShapeVisual()?;
        let rim_geo = c.CreateRoundedRectangleGeometry()?;
        let rim_shape = c.CreateSpriteShapeWithGeometry(&rim_geo)?;
        rim_shape.SetStrokeThickness(1.0)?;
        rim.Shapes()?.Append(&rim_shape)?;
        rim.SetIsVisible(false)?;
        root.Children()?.InsertAtTop(&rim)?;

        Ok(Self {
            gfx,
            _target: target,
            root,
            ambient_glow,
            ambient_glow_color: None,
            ambient_glow_visible: false,
            ambient_glow_size: None,
            ambient_glow_opacity: 0.0,
            shadow,
            body,
            clip_geo,
            backdrop,
            tint,
            content,
            brush,
            surface: None,
            surface_size: (0, 0),
            backdrop_key: None,
            wallpaper_mode: false,
            synced_gen: u64::MAX,
            close_deadline: None,
            last_window_rect: None,
            shadow_enabled: false,
            shadow_pad: 0,
            shadow_cache_key: None,
            anchor_override: None,
            stage,
            slide_from_frame: None,
            rim,
            rim_geo,
            rim_shape,
            rim_dark: None,
            highlight: None,
            bloom: None,
            caret: None,
            marquee: None,
            texts: TextLayer::default(),
            flipbook: None,
            pressed: false,
            pill_morph: None,
            attached_morph: None,
            shrink_tail: None,
        })
    }

    /// Enables or disables the 9-grid SDF contact+soft drop shadow around this
    /// floating panel (Smooth's `GlassStyle::new`).
    pub fn set_shadow(&mut self, enabled: bool) {
        self.shadow_enabled = enabled;
        if !enabled {
            self.shadow_pad = 0;
            let _ = self.shadow.SetIsVisible(false);
        }
    }

    /// Sets an explicit physical-pixel anchor for pop-in/pop-out scale (for
    /// example, the hovered bar icon centre on a `Popout`). Pass `None` to
    /// derive the anchor automatically from `slide_dp`.
    pub fn set_anchor(&mut self, anchor: Option<(f32, f32)>) {
        self.anchor_override = anchor;
    }

    /// Makes the panel slide its whole size out from under the frame `gap_dp`
    /// away, fading along with the slide, as Caelestia's panels do. The slide
    /// passed to [`Self::sync_animation`] then only picks the side.
    pub fn slide_from_frame(&mut self, gap_dp: f32) {
        self.slide_from_frame = Some(gap_dp);
    }

    /// Plays a subtle pop-in pulse anchored at `anchor` when switching cards
    /// inside an already-open pop-out.
    pub fn pop_pulse(&self, anchor: Option<(f32, f32)>) {
        let motion = current_motion();
        if motion.reduced {
            return;
        }
        let pad = self.shadow_pad as f32;
        let (ax, ay) = anchor.unwrap_or((
            self.surface_size.0 as f32 * 0.5,
            self.surface_size.1 as f32 * 0.5,
        ));
        let _ = self.root.SetCenterPoint(Vector3 {
            X: ax + pad,
            Y: ay + pad,
            Z: 0.0,
        });
        if let Some(s) = motion.panel() {
            // A push, not a jump to a smaller size: about 4% at its deepest.
            let push = -0.1 * s.omega;
            let _ = spring_kick(&self.root, h!("Scale.X"), 1.0, push, s);
            let _ = spring_kick(&self.root, h!("Scale.Y"), 1.0, push, s);
        }
        let _ = fade_from(&self.content, Some(0.55), 1.0, motion.content_in());
    }

    /// Springs the whole panel slightly down under pointer press (`Glass::press`)
    /// and back to `1.0` on release.
    pub fn set_pressed(&mut self, down: bool, anchor: Option<(f32, f32)>) {
        if self.pressed == down {
            return;
        }
        self.pressed = down;
        let pad = self.shadow_pad as f32;
        let (ax, ay) = anchor.unwrap_or((
            self.surface_size.0 as f32 * 0.5,
            self.surface_size.1 as f32 * 0.5,
        ));
        let _ = self.root.SetCenterPoint(Vector3 {
            X: ax + pad,
            Y: ay + pad,
            Z: 0.0,
        });
        let target = if down { SCALE_PRESSED } else { 1.0 };
        match current_motion().feedback() {
            Some(s) => {
                let _ = spring_to(&self.root, h!("Scale.X"), target, s);
                let _ = spring_to(&self.root, h!("Scale.Y"), target, s);
            }
            None => {
                let _ = put(&self.root, h!("Scale.X"), target);
                let _ = put(&self.root, h!("Scale.Y"), target);
            }
        }
    }

    /// Insets the active gliding highlight pill by `by_px` on pointer press
    /// (`parts::Frame::squeeze`), springing back when passed `0.0`.
    pub fn squeeze_highlight(&mut self, by_px: f32) {
        let Some(hl) = self.highlight.as_mut() else {
            return;
        };
        let Some((x, y, w, h)) = hl.at else {
            return;
        };
        if (hl.squeezed_px - by_px).abs() < 0.05 {
            return;
        }
        hl.squeezed_px = by_px;
        let inset = hl.stroke_px * 0.5 + by_px;
        let ax = x + inset;
        let ay = y + inset;
        let aw = (w - inset * 2.0).max(1.0);
        let ah = (h - inset * 2.0).max(1.0);
        let r = (hl.radius_px - inset).clamp(0.0, aw.min(ah) * 0.5);
        let _ = hl.geo.SetCornerRadius(Vector2 { X: r, Y: r });
        match current_motion().feedback() {
            Some(s) => {
                for (prop, val) in [
                    (h!("Offset.X"), ax),
                    (h!("Offset.Y"), ay),
                    (h!("Size.X"), aw),
                    (h!("Size.Y"), ah),
                ] {
                    let _ = spring_to(&hl.geo, prop, val, s);
                }
            }
            None => {
                let _ = hl.geo.SetOffset(Vector2 { X: ax, Y: ay });
                let _ = hl.geo.SetSize(Vector2 { X: aw, Y: ah });
                for (prop, val) in [
                    (h!("Offset.X"), ax),
                    (h!("Offset.Y"), ay),
                    (h!("Size.X"), aw),
                    (h!("Size.Y"), ah),
                ] {
                    let _ = put(&hl.geo, prop, val);
                }
            }
        }
    }

    /// Plays Smooth's squash-and-stretch hop (`play::hop`) anchored at the
    /// bottom-center of the visual.
    pub fn hop(&self, up_px: f32) {
        let time = current_motion().hop();
        if time.is_zero() || up_px <= 0.0 {
            return;
        }
        let pad = self.shadow_pad as f32;
        let _ = self.root.SetCenterPoint(Vector3 {
            X: self.surface_size.0 as f32 * 0.5 + pad,
            Y: self.surface_size.1 as f32 + pad,
            Z: 0.0,
        });
        let c = &self.gfx.compositor;
        let Ok(rise) = c.CreateCubicBezierEasingFunction(
            Vector2 { X: 0.2, Y: 0.75 },
            Vector2 { X: 0.45, Y: 1.0 },
        ) else {
            return;
        };
        let Ok(fall) = c.CreateCubicBezierEasingFunction(
            Vector2 { X: 0.55, Y: 0.0 },
            Vector2 { X: 0.8, Y: 0.25 },
        ) else {
            return;
        };
        let move_through = |name: &HSTRING, keys: &[(f32, f32, &CubicBezierEasingFunction)]| {
            let Ok(a) = c.CreateScalarKeyFrameAnimation() else {
                return;
            };
            for (t, x, e) in keys {
                let _ = a.InsertKeyFrameWithEasingFunction(*t, *x, *e);
            }
            let _ = a.SetDuration(span(time));
            let _ = self.root.StartAnimation(name, &a);
        };
        move_through(
            h!("Offset.Y"),
            &[
                (0.08, 0.0, &fall),
                (0.36, -up_px, &rise),
                (0.64, 0.0, &fall),
                (0.80, -up_px * 0.16, &rise),
                (1.0, 0.0, &fall),
            ],
        );
        move_through(
            h!("Scale.X"),
            &[
                (0.08, 1.08, &fall),
                (0.24, 0.95, &rise),
                (0.60, 0.98, &fall),
                (0.70, 1.10, &rise),
                (1.0, 1.0, &rise),
            ],
        );
        move_through(
            h!("Scale.Y"),
            &[
                (0.08, 0.88, &fall),
                (0.24, 1.07, &rise),
                (0.60, 1.02, &fall),
                (0.70, 0.88, &rise),
                (1.0, 1.0, &rise),
            ],
        );
    }

    /// Plays Smooth's velocity-impulse dip (`play::dip`) downward then springing
    /// back to rest.
    pub fn dip(&self, down_px: f32) {
        let Some(s) = current_motion().bounce() else {
            return;
        };
        if down_px <= 0.0 {
            return;
        }
        let Ok(a) = self.gfx.compositor.CreateSpringScalarAnimation() else {
            return;
        };
        let _ = a.SetDampingRatio(s.zeta);
        let _ = a.SetPeriod(span(s.period()));
        if let Ok(fin) = single(0.0) {
            let _ = a.SetFinalValue(&fin);
        }
        let _ = a.SetInitialVelocity(down_px * s.omega * 1.7);
        let _ = self.root.StartAnimation(h!("Offset.Y"), &a);
    }

    /// Shows exactly these texts over the picture, one of them scrolling if
    /// `marquee` is given. A slot whose text changed fades to the new one.
    pub fn set_texts(
        &mut self,
        texts: &[TextStrip],
        marquee: Option<MarqueeSpec<'_>>,
    ) -> Result<()> {
        let was = self.marquee.as_ref().map(|m| m.slot);
        let is = marquee.as_ref().map(|m| m.slot);
        let swapped = is.is_some_and(|slot| was == Some(slot) || self.texts.has(slot));
        let kids = self.content.Children()?;
        self.texts.set(&self.gfx, &kids, texts, was, is)?;
        if is.is_none()
            && was.is_some_and(|slot| self.texts.has(slot))
            && let Some(prev) = self.marquee.take()
        {
            self.texts.leave(prev.visual);
        }
        self.set_marquee(marquee, swapped);
        Ok(())
    }

    /// Places or clears a zero-CPU GPU scrolling marquee strip (`parts::Marquee`)
    /// with soft left/right alpha fades. `swapped` fades it in for the text
    /// that was there.
    fn set_marquee(&mut self, spec: Option<MarqueeSpec<'_>>, swapped: bool) {
        let Some(spec) = spec else {
            if let Some(prev) = self.marquee.take() {
                detach(&prev.visual);
            }
            return;
        };
        let (rx, ry, rw, rh) = spec.rect;
        if rw <= 1.0 || rh <= 1.0 || spec.strip.width == 0 || spec.strip.height == 0 {
            self.set_marquee(None, false);
            return;
        }
        let key = (
            rx.round() as i32,
            ry.round() as i32,
            rw.round() as i32,
            rh.round() as i32,
            spec.stride_px.round() as i32,
            spec.content_key,
        );
        if self.marquee.as_ref().is_some_and(|m| m.key == key) {
            return;
        }
        // Moved or resized with the same text, it is only replaced.
        let fades = swapped
            && self
                .marquee
                .as_ref()
                .is_none_or(|m| m.key.5 != spec.content_key);
        if let Some(prev) = self.marquee.take() {
            if fades {
                self.texts.leave(prev.visual);
            } else {
                detach(&prev.visual);
            }
        }
        let gfx = self.gfx.clone();
        let c = &gfx.compositor;
        let made = (|| -> Result<MarqueeVisual> {
            let sw = spec.strip.width as i32;
            let sh = spec.strip.height as i32;
            let surface = gfx.surfaces.CreateDrawingSurface(
                Size {
                    Width: sw as f32,
                    Height: sh as f32,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DirectXAlphaMode::Premultiplied,
            )?;
            upload_surface_pixels(&surface, sw, sh, &spec.strip.pixels_pbgra)?;

            let src_brush = c.CreateSurfaceBrushWithSurface(&surface)?;
            src_brush.SetStretch(CompositionStretch::None)?;
            src_brush.SetHorizontalAlignmentRatio(0.0)?;
            src_brush.SetVerticalAlignmentRatio(0.5)?;

            let mask = c.CreateLinearGradientBrush()?;
            mask.SetStartPoint(Vector2 { X: 0.0, Y: 0.5 })?;
            mask.SetEndPoint(Vector2 { X: 1.0, Y: 0.5 })?;
            let soft = (spec.soft_px / rw).clamp(0.02, 0.25);
            for (at, alpha) in [(0.0, 0u8), (soft, 255), (1.0 - soft, 255), (1.0, 0)] {
                mask.ColorStops()?
                    .Append(&c.CreateColorGradientStopWithOffsetAndColor(
                        at,
                        ui_color_bgra([255, 255, 255, alpha]),
                    )?)?;
            }

            let masked = c.CreateMaskBrush()?;
            masked.SetSource(&src_brush)?;
            masked.SetMask(&mask)?;

            let visual = c.CreateSpriteVisual()?;
            visual.SetOffset(Vector3 {
                X: rx,
                Y: ry,
                Z: 0.0,
            })?;
            visual.SetSize(Vector2 { X: rw, Y: rh })?;
            visual.SetBrush(&masked)?;
            if fades {
                arrive(&visual)?;
            }
            self.body.Children()?.InsertAtTop(&visual)?;

            if animations_enabled() && spec.stride_px > 1.0 {
                let (rest_s, travel_s) = marquee_timings(spec.stride_px, spec.strip.scale);
                let total_s = rest_s + travel_s;
                let anim = c.CreateScalarKeyFrameAnimation()?;
                let linear = c.CreateLinearEasingFunction()?;
                anim.InsertKeyFrame(0.0, 0.0)?;
                anim.InsertKeyFrame(rest_s / total_s, 0.0)?;
                anim.InsertKeyFrameWithEasingFunction(1.0, -spec.stride_px.round(), &linear)?;
                anim.SetDuration(span(Duration::from_secs_f32(total_s)))?;
                anim.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                src_brush.StartAnimation(h!("Offset.X"), &anim)?;
            }

            Ok(MarqueeVisual {
                slot: spec.slot,
                visual,
                _surface: surface,
                key,
            })
        })();
        if let Ok(mv) = made {
            self.marquee = Some(mv);
        }
    }

    /// Removes the flipbook visual and frees its drawing surface.
    fn remove_flipbook(&mut self) -> Result<()> {
        if let Some(prev) = self.flipbook.take()
            && let Ok(kids) = self.content.Children()
        {
            kids.Remove(&prev.visual)?;
        }
        Ok(())
    }

    /// Places all frames of a clip as one strip over `content`, or removes it
    /// on `None`. With an unchanged key it only moves the visual and the strip,
    /// so it is cheap to call on every tick.
    pub fn set_flipbook(&mut self, spec: Option<FlipbookSpec<'_>>) -> Result<()> {
        let Some(spec) = spec else {
            return self.remove_flipbook();
        };
        if let Some(fb) = self.flipbook.as_mut()
            && fb.key == spec.key
        {
            if fb.pos != spec.pos {
                fb.visual.SetOffset(Vector3 {
                    X: spec.pos.0 as f32,
                    Y: spec.pos.1 as f32,
                    Z: 0.0,
                })?;
                fb.pos = spec.pos;
            }
            return self.show_flipbook_frame(spec.index);
        }
        let Some((w, frame_h, count, pixels)) = stack_frames(spec.frames) else {
            // An empty or inconsistent clip must not leave a stale frame up.
            return self.remove_flipbook();
        };
        let strip_h = frame_h * count as i32;
        let gfx = self.gfx.clone();
        let c = &gfx.compositor;
        let made = (|| -> Result<FlipbookVisual> {
            let surface = gfx.surfaces.CreateDrawingSurface(
                Size {
                    Width: w as f32,
                    Height: strip_h as f32,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DirectXAlphaMode::Premultiplied,
            )?;
            upload_surface_pixels(&surface, w, strip_h, &pixels)?;
            let brush = c.CreateSurfaceBrushWithSurface(&surface)?;
            brush.SetStretch(CompositionStretch::None)?;
            brush.SetHorizontalAlignmentRatio(0.0)?;
            brush.SetVerticalAlignmentRatio(0.0)?;
            let index = spec.index.min(count - 1);
            brush.SetOffset(Vector2 {
                X: 0.0,
                Y: -(index as f32 * frame_h as f32),
            })?;
            let visual = c.CreateSpriteVisual()?;
            visual.SetOffset(Vector3 {
                X: spec.pos.0 as f32,
                Y: spec.pos.1 as f32,
                Z: 0.0,
            })?;
            visual.SetSize(Vector2 {
                X: w as f32,
                Y: frame_h as f32,
            })?;
            visual.SetBrush(&brush)?;
            self.content.Children()?.InsertAtTop(&visual)?;
            Ok(FlipbookVisual {
                visual,
                brush,
                _surface: surface,
                pos: spec.pos,
                frame_h,
                count,
                index,
                key: spec.key,
            })
        })();
        let fb = made?;
        // Add the new strip before removing the old one, so there is no blank gap.
        let prev = self.flipbook.replace(fb);
        if let Some(prev) = prev
            && let Ok(kids) = self.content.Children()
        {
            kids.Remove(&prev.visual)?;
        }
        Ok(())
    }

    /// Shows `index` by moving the brush offset one frame at a time.
    /// No drawing and no upload.
    fn show_flipbook_frame(&mut self, index: usize) -> Result<()> {
        let Some(fb) = self.flipbook.as_mut() else {
            return Ok(());
        };
        let index = index.min(fb.count - 1);
        if index == fb.index {
            return Ok(());
        }
        fb.brush.SetOffset(Vector2 {
            X: 0.0,
            Y: -(index as f32 * fb.frame_h as f32),
        })?;
        fb.index = index;
        Ok(())
    }

    /// Moves or hides a GPU-springing rounded highlight pill over `content`
    /// (Smooth's `parts::Frame` technique). All pixel values are physical.
    pub fn set_highlight(
        &mut self,
        rect: Option<(f32, f32, f32, f32)>,
        radius_px: f32,
        fill_bgra: [u8; 4],
        stroke_bgra: [u8; 4],
        stroke_px: f32,
    ) {
        let Some((x, y, w, h)) = rect else {
            if let Some(hl) = self.highlight.as_mut()
                && hl.at.take().is_some()
            {
                hl.squeezed_px = 0.0;
                let _ = fade_from(&hl.visual, None, 0.0, current_motion().content_out());
            }
            return;
        };
        if self.highlight.is_none() {
            let c = &self.gfx.compositor;
            let made = (|| -> Result<HighlightVisual> {
                let visual = c.CreateShapeVisual()?;
                visual.SetSize(Vector2 {
                    X: self.surface_size.0.max(1) as f32,
                    Y: self.surface_size.1.max(1) as f32,
                })?;
                visual.SetOpacity(0.0)?;
                let geo = c.CreateRoundedRectangleGeometry()?;
                let shape = c.CreateSpriteShapeWithGeometry(&geo)?;
                visual.Shapes()?.Append(&shape)?;
                self.body.Children()?.InsertAtTop(&visual)?;
                Ok(HighlightVisual {
                    visual,
                    geo,
                    shape,
                    at: None,
                    colors: None,
                    stroke_px: 0.0,
                    radius_px: 0.0,
                    squeezed_px: 0.0,
                })
            })();
            match made {
                Ok(hl) => self.highlight = Some(hl),
                Err(_) => return,
            }
        }
        let Some(hl) = self.highlight.as_mut() else {
            return;
        };
        hl.stroke_px = stroke_px;
        hl.radius_px = radius_px;
        hl.squeezed_px = 0.0;
        let c = &self.gfx.compositor;
        let color_key = (fill_bgra, stroke_bgra, stroke_px);
        if hl.colors != Some(color_key) {
            hl.colors = Some(color_key);
            if fill_bgra[3] > 0
                && let Ok(b) = c.CreateColorBrushWithColor(ui_color_bgra(fill_bgra))
            {
                let _ = hl.shape.SetFillBrush(&b);
            } else {
                let _ = hl.shape.SetFillBrush(None);
            }
            if stroke_bgra[3] > 0 && stroke_px > 0.0 {
                let _ = hl.shape.SetStrokeThickness(stroke_px);
                if let Ok(b) = c.CreateColorBrushWithColor(ui_color_bgra(stroke_bgra)) {
                    let _ = hl.shape.SetStrokeBrush(&b);
                }
            } else {
                let _ = hl.shape.SetStrokeThickness(0.0);
                let _ = hl.shape.SetStrokeBrush(None);
            }
        }
        let target = (x, y, w, h);
        let was = hl.at.replace(target);
        if was == Some(target) {
            return;
        }
        let inset = stroke_px * 0.5;
        let ax = x + inset;
        let ay = y + inset;
        let aw = (w - stroke_px).max(1.0);
        let ah = (h - stroke_px).max(1.0);
        let r = (radius_px - inset).clamp(0.0, aw.min(ah) * 0.5);
        let _ = hl.geo.SetCornerRadius(Vector2 { X: r, Y: r });
        let motion = current_motion();
        let follow = was.is_some().then(|| motion.follow()).flatten();
        if let Some(s) = follow {
            for (prop, val) in [
                (h!("Offset.X"), ax),
                (h!("Offset.Y"), ay),
                (h!("Size.X"), aw),
                (h!("Size.Y"), ah),
            ] {
                let _ = spring_to(&hl.geo, prop, val, s);
            }
        } else {
            let _ = hl.geo.SetOffset(Vector2 { X: ax, Y: ay });
            let _ = hl.geo.SetSize(Vector2 { X: aw, Y: ah });
            for (prop, val) in [
                (h!("Offset.X"), ax),
                (h!("Offset.Y"), ay),
                (h!("Size.X"), aw),
                (h!("Size.Y"), ah),
            ] {
                let _ = put(&hl.geo, prop, val);
            }
        }
        if was.is_none() {
            let _ = fade_from(&hl.visual, None, 1.0, motion.content_in());
        }
    }

    /// Fires a one-shot GPU radial light bloom expanding from `click_at` inside
    /// `rect` (Smooth's `play::bloom`). Costs 0% CPU after creation.
    pub fn bloom(
        &mut self,
        rect: (f32, f32, f32, f32),
        radius_px: f32,
        click_at: (f32, f32),
        color_bgra: [u8; 4],
    ) {
        if !animations_enabled() {
            return;
        }
        let (rx, ry, rw, rh) = rect;
        if rw <= 1.0 || rh <= 1.0 {
            return;
        }
        if let Some(prev) = self.bloom.take()
            && let Ok(kids) = self.body.Children()
        {
            let _ = kids.Remove(&prev);
        }
        let c = &self.gfx.compositor;
        let made = (|| -> Result<ContainerVisual> {
            let spot = c.CreateContainerVisual()?;
            spot.SetOffset(Vector3 {
                X: rx,
                Y: ry,
                Z: 0.0,
            })?;
            spot.SetSize(Vector2 { X: rw, Y: rh })?;
            let geo = c.CreateRoundedRectangleGeometry()?;
            geo.SetSize(Vector2 { X: rw, Y: rh })?;
            let q = radius_px.clamp(0.0, rw.min(rh) * 0.5);
            geo.SetCornerRadius(Vector2 { X: q, Y: q })?;
            spot.SetClip(&c.CreateGeometricClipWithGeometry(&geo)?)?;

            let lx = (click_at.0 - rx).clamp(0.0, rw);
            let ly = (click_at.1 - ry).clamp(0.0, rh);
            let reach = lx.max(rw - lx).hypot(ly.max(rh - ly)) * 1.35;
            let sprite = c.CreateSpriteVisual()?;
            sprite.SetSize(Vector2 {
                X: reach * 2.0,
                Y: reach * 2.0,
            })?;
            sprite.SetOffset(Vector3 {
                X: lx - reach,
                Y: ly - reach,
                Z: 0.0,
            })?;
            sprite.SetCenterPoint(Vector3 {
                X: reach,
                Y: reach,
                Z: 0.0,
            })?;
            let brush = c.CreateRadialGradientBrush()?;
            let [b, g, r, a] = color_bgra;
            for (at, k) in [(0.0, 1.0f32), (0.35, 0.62), (0.7, 0.18), (1.0, 0.0)] {
                let stop_col = [b, g, r, (f32::from(a) * k).round() as u8];
                brush.ColorStops()?.Append(
                    &c.CreateColorGradientStopWithOffsetAndColor(at, ui_color_bgra(stop_col))?,
                )?;
            }
            sprite.SetBrush(&brush)?;
            spot.Children()?.InsertAtTop(&sprite)?;
            self.body.Children()?.InsertAtTop(&spot)?;

            let dur = current_motion().bloom();
            if dur.is_zero() {
                return Ok(spot);
            }
            let zoom_anim = c.CreateScalarKeyFrameAnimation()?;
            zoom_anim.InsertKeyFrame(0.0, 0.12)?;
            zoom_anim.InsertKeyFrameWithEasingFunction(1.0, 1.0, &ease(c)?)?;
            zoom_anim.SetDuration(span(dur))?;
            sprite.StartAnimation(h!("Scale.X"), &zoom_anim)?;
            sprite.StartAnimation(h!("Scale.Y"), &zoom_anim)?;

            let op_anim = c.CreateScalarKeyFrameAnimation()?;
            for (t, v) in [(0.0, 0.7f32), (0.15, 1.0), (0.4, 0.75), (1.0, 0.0)] {
                op_anim.InsertKeyFrame(t, v)?;
            }
            op_anim.SetDuration(span(dur))?;
            sprite.StartAnimation(h!("Opacity"), &op_anim)?;
            Ok(spot)
        })();
        if let Ok(spot) = made {
            self.bloom = Some(spot);
        }
    }

    /// Places or hides a zero-CPU DWM blinking text caret (`parts::Caret`).
    /// Calling this on each keystroke resets the blink cycle to solid `1.0`.
    pub fn set_caret(&mut self, rect: Option<(f32, f32, f32, f32)>, color_bgra: [u8; 4]) {
        let Some((x, y, w, h)) = rect else {
            if let Some((v, _)) = self.caret.as_ref() {
                let _ = v.SetIsVisible(false);
            }
            return;
        };
        if self.caret.is_none() {
            let c = &self.gfx.compositor;
            let made = (|| -> Result<(SpriteVisual, [u8; 4])> {
                let v = c.CreateSpriteVisual()?;
                v.SetBrush(&c.CreateColorBrushWithColor(ui_color_bgra(color_bgra))?)?;
                self.body.Children()?.InsertAtTop(&v)?;
                Ok((v, color_bgra))
            })();
            match made {
                Ok(entry) => self.caret = Some(entry),
                Err(_) => return,
            }
        }
        let Some((v, col)) = self.caret.as_mut() else {
            return;
        };
        if *col != color_bgra
            && let Ok(b) = self
                .gfx
                .compositor
                .CreateColorBrushWithColor(ui_color_bgra(color_bgra))
        {
            let _ = v.SetBrush(&b);
            *col = color_bgra;
        }
        let _ = v.SetIsVisible(true);
        let _ = v.SetOffset(Vector3 {
            X: x.round(),
            Y: y.round(),
            Z: 0.0,
        });
        let _ = v.SetSize(Vector2 {
            X: w.max(1.5).round(),
            Y: h.max(2.0).round(),
        });
        if !animations_enabled() {
            let _ = v.SetOpacity(1.0);
            let _ = put(v, h!("Opacity"), 1.0);
            return;
        }
        let c = &self.gfx.compositor;
        let _ = (|| -> Result<()> {
            let anim = c.CreateScalarKeyFrameAnimation()?;
            let step = c.CreateStepEasingFunctionWithStepCount(1)?;
            anim.InsertKeyFrame(0.0, 1.0)?;
            anim.InsertKeyFrameWithEasingFunction(0.5, 0.0, &step)?;
            anim.InsertKeyFrameWithEasingFunction(1.0, 1.0, &step)?;
            anim.SetDuration(span(Duration::from_millis(1060)))?;
            anim.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
            v.StartAnimation(h!("Opacity"), &anim)
        })();
    }

    /// Updates the top-lit 1 px gradient glass rim brush when dark/light mode changes.
    fn sync_rim_brush(&mut self) -> Result<()> {
        let dark = BACKDROP_LOOK.get().dark;
        if self.rim_dark == Some(dark) {
            return Ok(());
        }
        self.rim_dark = Some(dark);
        let c = &self.gfx.compositor;
        let grad = c.CreateLinearGradientBrush()?;
        grad.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
        grad.SetEndPoint(Vector2 { X: 0.0, Y: 1.0 })?;
        let (top, bot) = if dark {
            ([255, 255, 255, 42], [255, 255, 255, 10])
        } else {
            ([255, 255, 255, 160], [0, 0, 0, 26])
        };
        grad.ColorStops()?
            .Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, ui_color_bgra(top))?)?;
        grad.ColorStops()?
            .Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, ui_color_bgra(bot))?)?;
        self.rim_shape.SetStrokeBrush(&grad)?;
        Ok(())
    }

    /// Uploads `frame` into the composition surface, updates rounded clip and
    /// live host-backdrop brush, and resizes/shows the host HWND when needed.
    pub fn upload(
        &mut self,
        hwnd: HWND,
        frame: &FrameBuffer,
        origin: (i32, i32),
        radius_px: f32,
        activate_show: bool,
    ) -> Result<()> {
        self.upload_with_backdrop(hwnd, frame, origin, radius_px, activate_show, true)
    }

    /// Variant of [`Self::upload`] that lets multi-card surfaces (such as
    /// stacked toast notifications) disable the host-backdrop sprite so gaps
    /// between cards stay fully transparent.
    pub fn upload_with_backdrop(
        &mut self,
        hwnd: HWND,
        frame: &FrameBuffer,
        origin: (i32, i32),
        radius_px: f32,
        activate_show: bool,
        allow_live_backdrop: bool,
    ) -> Result<()> {
        let canvas = (frame.width as i32, frame.height as i32);
        self.upload_on_canvas(
            hwnd,
            frame,
            origin,
            canvas,
            radius_px,
            activate_show,
            allow_live_backdrop,
        )
    }

    /// The upload itself. A `canvas` larger than the frame makes the window that
    /// large, with the frame at its top centre and still at `origin` on screen.
    #[allow(clippy::too_many_arguments)]
    fn upload_on_canvas(
        &mut self,
        hwnd: HWND,
        frame: &FrameBuffer,
        origin: (i32, i32),
        canvas: (i32, i32),
        radius_px: f32,
        activate_show: bool,
        allow_live_backdrop: bool,
    ) -> Result<()> {
        let w = frame.width as i32;
        let h = frame.height as i32;
        if w <= 0 || h <= 0 || frame.pixels_pbgra.len() != (w as usize * h as usize * 4) {
            return Ok(());
        }
        let dx = (canvas.0 - w) / 2;
        let size = Vector2 {
            X: w as f32,
            Y: h as f32,
        };
        let r = radius_px.clamp(0.0, (w.min(h) as f32) * 0.5);
        if self.pill_morph.take().is_some() {
            let _ = self.clip_geo.StopAnimation(h!("Offset"));
            let _ = self.clip_geo.StopAnimation(h!("Size"));
            let _ = self.clip_geo.StopAnimation(h!("CornerRadius"));
            let _ = self.clip_geo.SetOffset(Vector2::default());
            let _ = self.rim_geo.StopAnimation(h!("Offset"));
            let _ = self.rim_geo.StopAnimation(h!("Size"));
            let _ = self.rim_geo.StopAnimation(h!("CornerRadius"));
            let _ = self.backdrop.StopAnimation(h!("Offset"));
            let _ = self.backdrop.StopAnimation(h!("Size"));
            let _ = self.backdrop.SetOffset(Vector3::default());
            let _ = self.tint.StopAnimation(h!("Offset"));
            let _ = self.tint.StopAnimation(h!("Size"));
            let _ = self.tint.SetOffset(Vector3::default());
            let _ = self.shadow.StopAnimation(h!("Offset"));
            let _ = self.shadow.StopAnimation(h!("Size"));
            let _ = self.content.SetOffset(Vector3::default());
        }
        let use_shadow = self.shadow_enabled && r > 0.5;
        let pad = if use_shadow {
            (28.0 * frame.scale.max(0.5)).round() as i32
        } else {
            0
        };
        let pad_f = pad as f32;
        if self.shadow_pad != pad {
            self.shadow_pad = pad;
            unsafe {
                if pad > 0 {
                    let _ = SetPropW(hwnd, SHADOW_PAD_PROP, Some(HANDLE(pad as isize as _)));
                } else {
                    let _ = RemovePropW(hwnd, SHADOW_PAD_PROP);
                }
            }
        }
        let root_size = Vector2 {
            X: (canvas.0 + pad * 2) as f32,
            Y: (canvas.1 + pad * 2) as f32,
        };
        self.root.SetSize(root_size)?;
        self.body.SetOffset(Vector3 {
            X: pad_f + dx as f32,
            Y: pad_f,
            Z: 0.0,
        })?;
        self.body.SetSize(size)?;
        self.tint.SetSize(size)?;
        self.content.SetSize(size)?;
        if let Some(hl) = self.highlight.as_ref() {
            let _ = hl.visual.SetSize(size);
        }
        if use_shadow {
            self.sync_shadow_brush(frame.scale, BACKDROP_LOOK.get().dark)?;
            self.shadow.SetOffset(Vector3 {
                X: 0.0,
                Y: (pad_f * 0.18).round(),
                Z: 0.0,
            })?;
            self.shadow.SetSize(root_size)?;
            self.shadow.SetIsVisible(true)?;
        } else {
            self.shadow.SetIsVisible(false)?;
        }
        self.clip_geo.SetSize(size)?;
        self.clip_geo.SetCornerRadius(Vector2 { X: r, Y: r })?;
        if r > 0.5 {
            self.sync_rim_brush()?;
            self.rim.SetOffset(Vector3 {
                X: pad_f,
                Y: pad_f,
                Z: 0.0,
            })?;
            self.rim.SetSize(size)?;
            self.rim_geo.SetOffset(Vector2 { X: 0.5, Y: 0.5 })?;
            self.rim_geo.SetSize(Vector2 {
                X: (size.X - 1.0).max(0.0),
                Y: (size.Y - 1.0).max(0.0),
            })?;
            let rr = (r - 0.5).max(0.0);
            self.rim_geo.SetCornerRadius(Vector2 { X: rr, Y: rr })?;
            self.rim.SetIsVisible(true)?;
        } else {
            self.rim.SetIsVisible(false)?;
        }

        self.sync_backdrop(allow_live_backdrop, origin, size)?;
        self.draw_or_recover(w, h, &frame.pixels_pbgra)?;

        let rect = RECT {
            left: origin.0 - dx - pad,
            top: origin.1 - pad,
            right: origin.0 - dx + canvas.0 + pad,
            bottom: origin.1 + canvas.1 + pad,
        };
        if self.last_window_rect != Some(rect) {
            let mut flags = SWP_SHOWWINDOW;
            if !activate_show {
                flags |= SWP_NOACTIVATE;
            }
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    canvas.0 + pad * 2,
                    canvas.1 + pad * 2,
                    flags,
                );
            }
            self.last_window_rect = Some(rect);
        }
        self.root.SetIsVisible(true)?;
        Ok(())
    }

    fn sync_shadow_brush(&mut self, scale: f32, dark: bool) -> Result<()> {
        let scale_q = (scale.max(0.5) * 100.0).round() as u32;
        let key = (scale_q, dark);
        if self.shadow_cache_key == Some(key) {
            return Ok(());
        }
        self.shadow_cache_key = Some(key);
        let existing = SHADOW_BRUSHES.with(|slot| {
            slot.borrow()
                .iter()
                .find(|(k, ..)| *k == key)
                .map(|(_, b, _)| b.clone())
        });
        if let Some(brush) = existing {
            self.shadow.SetBrush(&brush)?;
            return Ok(());
        }
        let s = scale_q as f32 / 100.0;
        let reach = (28.0 * s).round().max(8.0);
        let corner = (18.0 * s).round().max(6.0);
        let strength = if dark { 0.58 } else { 0.34 };
        let inset = reach + corner;
        let n = (inset * 2.0) as u32 + 2;
        let px = shadow_pixels(n, reach, corner, strength);
        let surface = self.gfx.surfaces.CreateDrawingSurface(
            Size {
                Width: n as f32,
                Height: n as f32,
            },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        upload_surface_pixels(&surface, n as i32, n as i32, &px)?;
        let src_brush = self
            .gfx
            .compositor
            .CreateSurfaceBrushWithSurface(&surface)?;
        src_brush.SetStretch(CompositionStretch::Fill)?;
        let nine = self.gfx.compositor.CreateNineGridBrush()?;
        nine.SetInsets(inset)?;
        nine.SetSource(&src_brush)?;
        self.shadow.SetBrush(&nine)?;
        SHADOW_BRUSHES.with(|slot| slot.borrow_mut().push((key, nine, surface)));
        Ok(())
    }

    fn restore_backdrop_geometry(&self, panel_size: Vector2) -> Result<()> {
        if let Some(m) = self.pill_morph.as_ref() {
            let c = &self.gfx.compositor;
            let expr = |src: &HSTRING| -> Result<ExpressionAnimation> {
                let e = c.CreateExpressionAnimationWithExpression(src)?;
                e.SetReferenceParameter(h!("g"), &m.props)?;
                Ok(e)
            };
            self.backdrop.StartAnimation(
                h!("Offset"),
                &expr(h!("Vector3((g.canvas_w - g.w) * 0.5, 0, 0)"))?,
            )?;
            self.backdrop
                .StartAnimation(h!("Size"), &expr(h!("Vector2(g.w, g.h)"))?)?;
        } else {
            let _ = self.backdrop.StopAnimation(h!("Offset"));
            let _ = self.backdrop.StopAnimation(h!("Size"));
            self.backdrop.SetOffset(Vector3::default())?;
            self.backdrop.SetSize(panel_size)?;
        }
        Ok(())
    }

    fn sync_backdrop(
        &mut self,
        allow_live: bool,
        origin: (i32, i32),
        panel_size: Vector2,
    ) -> Result<()> {
        let look = BACKDROP_LOOK.get();
        let on = allow_live && look.enabled;
        let dark = look.dark;
        let fallback = look.solid_fallback_bgra;
        let wp_gen = WALLPAPER_GEN.with(Cell::get);
        let use_live = on && windows_transparency_enabled();
        let (ox, oy) = if use_live { (0, 0) } else { origin };
        let key = (on, dark, fallback, wp_gen, ox, oy);
        if self.backdrop_key == Some(key) {
            if on && !self.wallpaper_mode && self.pill_morph.is_none() {
                self.backdrop.SetOffset(Vector3::default())?;
                self.backdrop.SetSize(panel_size)?;
            }
            return Ok(());
        }
        let mode_changed = self.backdrop_key.is_none_or(|prev| {
            prev.0 != on || prev.1 != dark || prev.2 != fallback || prev.3 != wp_gen
        });
        self.backdrop_key = Some(key);
        if !on {
            self.wallpaper_mode = false;
            self.backdrop.SetIsVisible(false)?;
            self.tint.SetIsVisible(false)?;
            return Ok(());
        }
        let c = &self.gfx.compositor;
        if mode_changed {
            let tint_brush = c.CreateLinearGradientBrush()?;
            tint_brush.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
            tint_brush.SetEndPoint(Vector2 { X: 0.0, Y: 1.0 })?;
            let (top, bot) = if dark {
                ([255, 255, 255, 18], [0, 0, 0, 34])
            } else {
                ([255, 255, 255, 72], [0, 0, 0, 12])
            };
            tint_brush
                .ColorStops()?
                .Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, ui_color_bgra(top))?)?;
            tint_brush
                .ColorStops()?
                .Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, ui_color_bgra(bot))?)?;
            self.tint.SetBrush(&tint_brush)?;
        }
        let applied_live = if use_live {
            if mode_changed {
                (|| -> Result<()> {
                    let behind = c.CreateHostBackdropBrush()?;
                    let src = CompositionEffectSourceParameter::Create(h!("behind"))?;
                    let sat = if dark { 1.55 } else { 1.35 };
                    let fx = SaturationEffect::create(src.cast::<IGraphicsEffectSource>()?, sat);
                    let brush = c.CreateEffectFactory(&fx)?.CreateBrush()?;
                    brush.SetSourceParameter(h!("behind"), &behind)?;
                    self.backdrop.SetBrush(&brush)?;
                    Ok(())
                })()
                .is_ok()
            } else {
                true
            }
        } else {
            false
        };
        let applied_wallpaper = if !applied_live {
            let wp = WALLPAPER_BACKDROPS.with(|slot| {
                let list = slot.borrow();
                list.iter()
                    .find(|(m, ..)| {
                        origin.0 >= m.left
                            && origin.0 < m.right
                            && origin.1 >= m.top
                            && origin.1 < m.bottom
                    })
                    .or_else(|| list.first())
                    .cloned()
            });
            if let Some((mon, _img_w, _img_h, surface)) = wp {
                (|| -> Result<()> {
                    // Match `bar.rs` and `frame.rs` 1:1: full monitor-aligned blurred
                    // wallpaper surface with no extra saturation shift or sheen tint,
                    // clipped to the panel (or morphing pill) by `self.body`.
                    let sb = c.CreateSurfaceBrushWithSurface(&surface)?;
                    sb.SetStretch(CompositionStretch::Fill)?;
                    sb.SetBitmapInterpolationMode(CompositionBitmapInterpolationMode::Linear)?;
                    self.backdrop.SetBrush(&sb)?;
                    let _ = self.backdrop.StopAnimation(h!("Offset"));
                    let _ = self.backdrop.StopAnimation(h!("Size"));
                    self.backdrop.SetOffset(Vector3 {
                        X: (mon.left - origin.0) as f32,
                        Y: (mon.top - origin.1) as f32,
                        Z: 0.0,
                    })?;
                    self.backdrop.SetSize(Vector2 {
                        X: (mon.right - mon.left).max(1) as f32,
                        Y: (mon.bottom - mon.top).max(1) as f32,
                    })?;
                    Ok(())
                })()
                .is_ok()
            } else {
                false
            }
        } else {
            false
        };
        if applied_wallpaper {
            self.wallpaper_mode = true;
            self.tint.SetIsVisible(false)?;
        } else {
            if self.wallpaper_mode || (!applied_live && self.pill_morph.is_none()) {
                self.restore_backdrop_geometry(panel_size)?;
            } else if applied_live && self.pill_morph.is_none() {
                self.backdrop.SetOffset(Vector3::default())?;
                self.backdrop.SetSize(panel_size)?;
            }
            self.wallpaper_mode = false;
            if !applied_live {
                let solid = c.CreateColorBrushWithColor(ui_color_bgra(fallback))?;
                self.backdrop.SetBrush(&solid)?;
            }
            self.tint.SetIsVisible(applied_live)?;
        }
        self.backdrop.SetIsVisible(true)?;
        Ok(())
    }

    /// Draws the frame, once more on a new device if the old one was lost.
    fn draw_or_recover(&mut self, w: i32, h: i32, pixels: &[u8]) -> Result<()> {
        let Err(err) = self.draw_pixels(w, h, pixels) else {
            return Ok(());
        };
        if !self.gfx.recover() {
            return Err(err);
        }
        self.surface = None;
        self.surface_size = (0, 0);
        // The pixels of these died with the device; the caller re-sets them.
        let _ = self.remove_flipbook();
        self.texts.clear();
        self.set_marquee(None, false);
        self.draw_pixels(w, h, pixels)
    }

    fn draw_pixels(&mut self, w: i32, h: i32, pixels: &[u8]) -> Result<()> {
        if self.surface.is_none() {
            let s = self.gfx.surfaces.CreateDrawingSurface(
                Size {
                    Width: w as f32,
                    Height: h as f32,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DirectXAlphaMode::Premultiplied,
            )?;
            self.brush.SetSurface(&s)?;
            self.surface = Some(s);
            self.surface_size = (w, h);
        }
        let surface = self.surface.as_ref().unwrap();
        if self.surface_size != (w, h) {
            let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
            unsafe {
                interop.Resize(SIZE { cx: w, cy: h })?;
            }
            self.surface_size = (w, h);
        }
        upload_surface_pixels(surface, w, h, pixels)
    }

    /// Hands off the analytical spring transition to DWM when `anim.generation()`
    /// changed since the last sync. Unchanged ticks never touch the compositor.
    pub fn sync_animation(&mut self, anim: &DrawerAnimator, slide_dp: (f32, f32), scale: f32) {
        let generation = anim.generation();
        if self.synced_gen == generation {
            return;
        }
        self.synced_gen = generation;
        let now = Instant::now();
        let state = anim.spring_state_at(now);
        let c = &self.gfx.compositor;
        let slide_dp = match self.slide_from_frame {
            Some(gap) => {
                let (w, h) = self.surface_size;
                full_slide(slide_dp, (w as f32 / scale, h as f32 / scale), gap)
            }
            None => slide_dp,
        };

        let (x0, x1, vx) = slide_endpoints(
            state.progress,
            state.target,
            state.velocity,
            slide_dp.0,
            scale,
        );
        let (y0, y1, vy) = slide_endpoints(
            state.progress,
            state.target,
            state.velocity,
            slide_dp.1,
            scale,
        );
        let (s0, s1, sv) = if self.slide_from_frame.is_some() {
            (1.0, 1.0, 0.0)
        } else {
            scale_endpoints(state.progress, state.target, state.velocity)
        };
        let pad = self.shadow_pad as f32;
        let (ax, ay) = self.anchor_override.unwrap_or_else(|| {
            slide_anchor(
                slide_dp,
                (self.surface_size.0 as f32, self.surface_size.1 as f32),
            )
        });
        let _ = self.root.SetCenterPoint(Vector3 {
            X: ax + pad,
            Y: ay + pad,
            Z: 0.0,
        });
        let _ = animate_axis(c, &self.root, h!("Offset.X"), x0, x1, vx, state.spring);
        let _ = animate_axis(c, &self.root, h!("Offset.Y"), y0, y1, vy, state.spring);
        let _ = animate_axis(c, &self.root, h!("Scale.X"), s0, s1, sv, state.spring);
        let _ = animate_axis(c, &self.root, h!("Scale.Y"), s0, s1, sv, state.spring);

        let motion = current_motion();
        let opening = state.target >= 0.5;
        let fade_dur = if state.spring.is_some() {
            if opening {
                motion.content_in()
            } else {
                motion.content_out()
            }
        } else {
            Duration::ZERO
        };
        let target_alpha = if opening { 1.0 } else { 0.0 };
        if let Some(gap) = self.slide_from_frame {
            let _ = self.clip_at_frame(slide_dp, pad - gap * scale);
            let (p, v) = (state.progress, state.velocity);
            let _ = animate_axis(
                c,
                &self.root,
                h!("Opacity"),
                p,
                target_alpha,
                v,
                state.spring,
            );
        } else {
            let _ = fade_from(&self.root, None, target_alpha, fade_dur);
        }

        if opening {
            self.close_deadline = None;
        } else {
            let wait = state.remaining.max(fade_dur);
            self.close_deadline = Some(now + wait);
        }
    }

    /// Cuts off the outer `inset` pixels of the window on the side the panel
    /// slides out from.
    fn clip_at_frame(&self, slide_dp: (f32, f32), inset: f32) -> Result<()> {
        let clip = self.gfx.compositor.CreateInsetClip()?;
        let inset = inset.max(0.0);
        if slide_dp.0 < 0.0 {
            clip.SetLeftInset(inset)?;
        } else if slide_dp.0 > 0.0 {
            clip.SetRightInset(inset)?;
        } else if slide_dp.1 < 0.0 {
            clip.SetTopInset(inset)?;
        } else {
            clip.SetBottomInset(inset)?;
        }
        self.stage.SetClip(&clip)
    }

    /// Drives Smooth-style expression-linked pill morphing (`w, h, r`) inside
    /// DWM for a floating island, plus a subtle content crossfade.
    pub fn upload_morphed_pill(
        &mut self,
        hwnd: HWND,
        frame: &FrameBuffer,
        top_centre: (i32, i32),
        radius_px: f32,
        allow_live_backdrop: bool,
        animate_from: Option<(f32, f32, f32)>,
    ) -> Result<()> {
        let (centre_x, top_y) = top_centre;
        let target_w = frame.width as f32;
        let target_h = frame.height as f32;
        if target_w <= 0.0 || target_h <= 0.0 {
            return Ok(());
        }
        self.drop_shrink_tail();
        self.attached_morph = None;
        let now = Instant::now();
        if self.pill_morph.is_none() {
            let c = &self.gfx.compositor;
            let props = c.CreatePropertySet()?;
            props.InsertScalar(h!("canvas_w"), target_w)?;
            props.InsertScalar(h!("pad"), 0.0)?;
            props.InsertScalar(h!("w"), target_w)?;
            props.InsertScalar(h!("h"), target_h)?;
            props.InsertScalar(h!("r"), radius_px)?;

            let expr = |src: &HSTRING| -> Result<ExpressionAnimation> {
                let e = c.CreateExpressionAnimationWithExpression(src)?;
                e.SetReferenceParameter(h!("g"), &props)?;
                Ok(e)
            };
            self.clip_geo.StartAnimation(
                h!("Offset"),
                &expr(h!("Vector2((g.canvas_w - g.w) * 0.5, 0)"))?,
            )?;
            self.clip_geo
                .StartAnimation(h!("Size"), &expr(h!("Vector2(g.w, g.h)"))?)?;
            self.clip_geo.StartAnimation(
                h!("CornerRadius"),
                &expr(h!("Vector2(Min(g.r, g.h * 0.5), Min(g.r, g.h * 0.5))"))?,
            )?;
            self.backdrop.StartAnimation(
                h!("Offset"),
                &expr(h!("Vector3((g.canvas_w - g.w) * 0.5, 0, 0)"))?,
            )?;
            self.backdrop
                .StartAnimation(h!("Size"), &expr(h!("Vector2(g.w, g.h)"))?)?;
            self.tint.StartAnimation(
                h!("Offset"),
                &expr(h!("Vector3((g.canvas_w - g.w) * 0.5, 0, 0)"))?,
            )?;
            self.tint
                .StartAnimation(h!("Size"), &expr(h!("Vector2(g.w, g.h)"))?)?;
            self.shadow.StartAnimation(
                h!("Offset"),
                &expr(h!("Vector3((g.canvas_w - g.w) * 0.5, g.pad * 0.18, 0)"))?,
            )?;
            self.shadow.StartAnimation(
                h!("Size"),
                &expr(h!("Vector2(g.w + g.pad * 2, g.h + g.pad * 2)"))?,
            )?;
            self.rim_geo.StartAnimation(
                h!("Offset"),
                &expr(h!("Vector2((g.canvas_w - g.w) * 0.5 + 0.5, 0.5)"))?,
            )?;
            self.rim_geo.StartAnimation(
                h!("Size"),
                &expr(h!("Vector2(Max(g.w - 1, 0), Max(g.h - 1, 0))"))?,
            )?;
            self.rim_geo.StartAnimation(
                h!("CornerRadius"),
                &expr(h!(
                    "Vector2(Max(Min(g.r, g.h * 0.5) - 0.5, 0), Max(Min(g.r, g.h * 0.5) - 0.5, 0))"
                ))?,
            )?;
            self.pill_morph = Some(PillMorph {
                props,
                w: Animated::new(target_w),
                h: Animated::new(target_h),
                r: Animated::new(radius_px),
                settle_deadline: None,
            });
        }

        let (cur_w, cur_h) = match (animate_from, self.pill_morph.as_ref()) {
            (Some((ow, oh, _)), _) => (ow, oh),
            (None, Some(m)) => (m.w.at(now).0, m.h.at(now).0),
            _ => (target_w, target_h),
        };
        let animated = animate_from.is_some() && animations_enabled();
        let canvas_w = if animated {
            cur_w.max(target_w).ceil()
        } else {
            target_w
        };
        let canvas_h = if animated {
            cur_h.max(target_h).ceil()
        } else {
            target_h
        };
        let use_shadow = self.shadow_enabled && radius_px > 0.5;
        let pad = if use_shadow {
            (28.0 * frame.scale.max(0.5)).round() as i32
        } else {
            0
        };
        let pad_f = pad as f32;
        if self.shadow_pad != pad {
            self.shadow_pad = pad;
            unsafe {
                if pad > 0 {
                    let _ = SetPropW(hwnd, SHADOW_PAD_PROP, Some(HANDLE(pad as isize as _)));
                } else {
                    let _ = RemovePropW(hwnd, SHADOW_PAD_PROP);
                }
            }
        }
        let origin = (centre_x - (canvas_w * 0.5).round() as i32, top_y);
        let canvas_size = Vector2 {
            X: canvas_w,
            Y: canvas_h,
        };

        // Upload content surface at its exact painted size, centred in the canvas.
        self.sync_backdrop(allow_live_backdrop, origin, canvas_size)?;
        let fw = frame.width as i32;
        let fh = frame.height as i32;
        self.draw_or_recover(fw, fh, &frame.pixels_pbgra)?;
        let root_size = Vector2 {
            X: canvas_w + pad_f * 2.0,
            Y: canvas_h + pad_f * 2.0,
        };
        self.root.SetSize(root_size)?;
        self.body.SetOffset(Vector3 {
            X: pad_f,
            Y: pad_f,
            Z: 0.0,
        })?;
        self.body.SetSize(canvas_size)?;
        if use_shadow {
            self.sync_shadow_brush(frame.scale, BACKDROP_LOOK.get().dark)?;
            self.shadow.SetIsVisible(true)?;
        } else {
            self.shadow.SetIsVisible(false)?;
        }
        self.sync_rim_brush()?;
        self.rim.SetOffset(Vector3 {
            X: pad_f,
            Y: pad_f,
            Z: 0.0,
        })?;
        self.rim.SetSize(canvas_size)?;
        self.rim.SetIsVisible(true)?;
        self.content.SetSize(Vector2 {
            X: target_w,
            Y: target_h,
        })?;
        self.content.SetOffset(Vector3 {
            X: (canvas_w - target_w) * 0.5,
            Y: 0.0,
            Z: 0.0,
        })?;

        let rect = RECT {
            left: origin.0 - pad,
            top: origin.1 - pad,
            right: origin.0 + canvas_w as i32 + pad,
            bottom: origin.1 + canvas_h as i32 + pad,
        };
        if self.last_window_rect != Some(rect) {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    canvas_w as i32 + pad * 2,
                    canvas_h as i32 + pad * 2,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE,
                );
            }
            self.last_window_rect = Some(rect);
        }
        self.root.SetIsVisible(true)?;

        let c = &self.gfx.compositor;
        if let Some(m) = self.pill_morph.as_mut() {
            m.props.InsertScalar(h!("canvas_w"), canvas_w)?;
            let _ = put(&m.props, h!("canvas_w"), canvas_w);
            m.props.InsertScalar(h!("pad"), pad_f)?;
            let _ = put(&m.props, h!("pad"), pad_f);
            let motion = current_motion();
            let spring = if animated {
                let expanding = target_w * target_h >= cur_w * cur_h;
                if expanding {
                    motion.panel()
                } else {
                    motion.retreat()
                }
            } else {
                None
            };
            if let Some((ow, oh, or)) = animate_from
                && m.w.settled(now)
                && m.h.settled(now)
            {
                m.w.set(ow);
                m.h.set(oh);
                m.r.set(or);
            }
            let _ = drive_prop(c, &m.props, h!("w"), &mut m.w, target_w, spring, now);
            let _ = drive_prop(c, &m.props, h!("h"), &mut m.h, target_h, spring, now);
            let _ = drive_prop(c, &m.props, h!("r"), &mut m.r, radius_px, spring, now);
            if animated {
                let _ = fade_from(&self.content, Some(0.35), 1.0, motion.content_in());
            } else {
                let _ = fade_from(&self.content, None, 1.0, Duration::ZERO);
            }
            let shrinking = canvas_w > target_w + 0.5 || canvas_h > target_h + 0.5;
            if shrinking && spring.is_some() {
                let rem =
                    m.w.left(now, 0.5)
                        .max(m.h.left(now, 0.5))
                        .max(Duration::from_millis(120));
                m.settle_deadline = Some(now + rem);
            } else {
                m.settle_deadline = None;
            }
        }
        Ok(())
    }

    /// True while a shrinking island needs one settle tick to compact
    /// its HWND once the DWM spring lands.
    pub fn needs_morph_settle(&self) -> bool {
        self.pill_morph
            .as_ref()
            .is_some_and(|m| m.settle_deadline.is_some())
            || self.shrink_tail.is_some()
    }

    /// Returns `true` once the shrink spring has landed and the caller should
    /// re-upload at the compact final size.
    pub fn check_morph_settled(&mut self) -> bool {
        if let Some(tail) = self.shrink_tail.as_ref() {
            if Instant::now() < tail.deadline {
                return false;
            }
            self.drop_shrink_tail();
            self.attached_morph = None;
            return true;
        }
        let Some(m) = self.pill_morph.as_mut() else {
            return false;
        };
        if m.settle_deadline.is_some_and(|d| Instant::now() >= d) {
            m.settle_deadline = None;
            true
        } else {
            false
        }
    }

    /// Shows the island attached to the bar. `from` is the size it had, when
    /// that changes; `fillet_px` is the width of the concave corner on each side.
    ///
    /// Growing, a clip opens over the new picture. Shrinking, the old picture
    /// stays below the new one and its shape shrinks to it, so the window keeps
    /// the old size until [`Self::check_morph_settled`].
    pub fn upload_attached(
        &mut self,
        hwnd: HWND,
        frame: &FrameBuffer,
        origin: (i32, i32),
        fillet_px: f32,
        radius_px: f32,
        from: Option<ShapeSize>,
    ) -> Result<()> {
        let now = Instant::now();
        let size = (frame.width as i32, frame.height as i32);
        let new = ShapeSize {
            w: frame.width as f32,
            h: frame.height as f32,
            r: radius_px,
        };
        let motion = current_motion();
        let moving = self.attached_morph.take().filter(|m| m.moving(now));

        let Some(old) = from.filter(|_| !motion.reduced) else {
            if let Some(m) = moving {
                if from.is_none() && m.origin == origin && self.surface_size == size {
                    // Only the content changed: let the shape finish its move.
                    self.attached_morph = Some(m);
                    return self.draw_or_recover(size.0, size.1, &frame.pixels_pbgra);
                }
                self.spring_clip(new, new, ShapeSize::default(), None)?;
            }
            self.drop_shrink_tail();
            return self.upload_on_canvas(hwnd, frame, origin, size, 0.0, false, false);
        };

        if moving.is_none() {
            // Left over from a move that ended before its settle tick came.
            self.drop_shrink_tail();
        }
        let mut m = moving.unwrap_or_else(|| AttachedMorph {
            w: Animated::new(old.w),
            h: Animated::new(old.h),
            r: Animated::new(old.r),
            origin,
        });
        m.origin = origin;
        let ((w, vw), (h, vh), (r, vr)) = (m.w.at(now), m.h.at(now), m.r.at(now));
        let cur = ShapeSize { w, h, r };
        let speed = ShapeSize {
            w: vw,
            h: vh,
            r: vr,
        };
        let shrinking = cur.shrinks_to(new);
        let spring = if shrinking {
            motion.retreat()
        } else {
            motion.panel()
        };
        m.w.go(now, new.w, spring);
        m.h.go(now, new.h, spring);
        m.r.go(now, new.r, spring);

        if shrinking {
            self.keep_shrink_tail()?;
            let canvas = shrink_canvas(cur, size);
            self.upload_on_canvas(hwnd, frame, origin, canvas, 0.0, false, false)?;
            self.spring_clip(new, new, ShapeSize::default(), None)?;
            if let Some(tail) = self.shrink_tail.as_mut() {
                tail.deadline = now + m.w.left(now, 0.5).max(m.h.left(now, 0.5));
                tail.visual.SetOffset(Vector3 {
                    X: ((canvas.0 as f32 - tail.width) * 0.5).round(),
                    Y: 0.0,
                    Z: 0.0,
                })?;
                let from = cur.clip_in(tail.width, fillet_px);
                let to = new.clip_in(tail.width, fillet_px);
                let v = [-vw * 0.5, -vr, vw, vh + vr, vr, vr];
                for (i, prop) in [
                    h!("Offset.X"),
                    h!("Offset.Y"),
                    h!("Size.X"),
                    h!("Size.Y"),
                    h!("CornerRadius.X"),
                    h!("CornerRadius.Y"),
                ]
                .into_iter()
                .enumerate()
                {
                    let c = &self.gfx.compositor;
                    animate_obj_axis(c, &tail.clip, prop, from[i], to[i], v[i], spring)?;
                }
            }
        } else {
            self.drop_shrink_tail();
            self.upload_on_canvas(hwnd, frame, origin, size, 0.0, false, false)?;
            self.spring_clip(cur, new, speed, spring)?;
        }
        self.attached_morph = Some(m);
        fade_from(&self.content, Some(0.35), 1.0, motion.content_in())
    }

    /// Moves the panel's own clip, centred over a picture of size `to`. The
    /// picture ends there, so an axis that would start larger starts at rest.
    fn spring_clip(
        &self,
        from: ShapeSize,
        to: ShapeSize,
        speed: ShapeSize,
        spring: Option<Spring>,
    ) -> Result<()> {
        let c = &self.gfx.compositor;
        let start = |from: f32, to: f32, v: f32| if from > to { (to, 0.0) } else { (from, v) };
        let (w, vw) = start(from.w, to.w, speed.w);
        let (h, vh) = start(from.h, to.h, speed.h);
        let x = (to.w - w) * 0.5;
        let geo = &self.clip_geo;
        animate_obj_axis(c, geo, h!("Offset.X"), x, 0.0, -vw * 0.5, spring)?;
        animate_obj_axis(c, geo, h!("Size.X"), w, to.w, vw, spring)?;
        animate_obj_axis(c, geo, h!("Size.Y"), h, to.h, vh, spring)
    }

    /// Moves the picture on screen below the body. During a shrink the one
    /// already there stays, because it is the larger.
    fn keep_shrink_tail(&mut self) -> Result<()> {
        if self.shrink_tail.is_some() {
            return Ok(());
        }
        let Some(surface) = self.surface.take() else {
            return Ok(());
        };
        let (w, h) = std::mem::take(&mut self.surface_size);
        let c = &self.gfx.compositor;
        let brush = c.CreateSurfaceBrushWithSurface(&surface)?;
        brush.SetStretch(CompositionStretch::None)?;
        brush.SetHorizontalAlignmentRatio(0.0)?;
        brush.SetVerticalAlignmentRatio(0.0)?;
        let visual = c.CreateSpriteVisual()?;
        visual.SetSize(Vector2 {
            X: w as f32,
            Y: h as f32,
        })?;
        visual.SetBrush(&brush)?;
        let clip = c.CreateRoundedRectangleGeometry()?;
        visual.SetClip(&c.CreateGeometricClipWithGeometry(&clip)?)?;
        self.texts.move_to(&visual.Children()?)?;
        self.root.Children()?.InsertBelow(&visual, &self.body)?;
        self.shrink_tail = Some(ShrinkTail {
            visual,
            clip,
            width: w as f32,
            deadline: Instant::now(),
        });
        Ok(())
    }

    fn drop_shrink_tail(&mut self) {
        if let Some(tail) = self.shrink_tail.take()
            && let Ok(kids) = self.root.Children()
        {
            let _ = kids.Remove(&tail.visual);
        }
    }

    /// Updates a soft radial ambient glow behind the panel (used by the Dynamic
    /// Island for album-art + audio-energy breathing). Passing `None` or zero
    /// intensity fades the glow out.
    pub fn set_ambient_glow(&mut self, color_bgra: Option<[u8; 4]>, intensity: f32) {
        let clamped = intensity.clamp(0.0, 0.55);
        let Some(color) = color_bgra.filter(|_| clamped > 0.01) else {
            if self.ambient_glow_opacity > 0.0 {
                self.fade_ambient_glow(0.0);
            }
            return;
        };
        let c = &self.gfx.compositor;
        if self.ambient_glow_color != Some(color) {
            self.ambient_glow_color = Some(color);
            if let Ok(brush) = c.CreateRadialGradientBrush() {
                let [b, g, r, _] = color;
                for (at, k) in [(0.0f32, 0.95f32), (0.45, 0.45), (0.78, 0.12), (1.0, 0.0)] {
                    let stop = [b, g, r, (255.0 * k).round() as u8];
                    if let Ok(stops) = brush.ColorStops()
                        && let Ok(gs) =
                            c.CreateColorGradientStopWithOffsetAndColor(at, ui_color_bgra(stop))
                    {
                        let _ = stops.Append(&gs);
                    }
                }
                let _ = self.ambient_glow.SetBrush(&brush);
            }
        }
        if let Ok(size) = self.root.Size() {
            let key = (size.X, size.Y);
            if self.ambient_glow_size != Some(key) {
                self.ambient_glow_size = Some(key);
                let _ = self.ambient_glow.SetSize(size);
                let _ = self.ambient_glow.SetOffset(Vector3::default());
            }
        }
        if !self.ambient_glow_visible {
            let _ = self.ambient_glow.SetIsVisible(true);
            self.ambient_glow_visible = true;
        }
        if (self.ambient_glow_opacity - clamped).abs() >= 0.008 {
            self.fade_ambient_glow(clamped);
        }
    }

    /// Lets the compositor take the glow from where it is now to `to`: quickly
    /// up, slowly down.
    fn fade_ambient_glow(&mut self, to: f32) {
        let time = if to > self.ambient_glow_opacity {
            GLOW_RISE
        } else {
            GLOW_FALL
        };
        self.ambient_glow_opacity = to;
        if !animations_enabled() {
            let _ = put(&self.ambient_glow, h!("Opacity"), to);
            return;
        }
        let c = &self.gfx.compositor;
        let _ = (|| -> Result<()> {
            let anim = c.CreateScalarKeyFrameAnimation()?;
            // Linear: an ease restarted at every sample would pulse.
            anim.InsertKeyFrameWithEasingFunction(1.0, to, &c.CreateLinearEasingFunction()?)?;
            anim.SetDuration(span(time))?;
            self.ambient_glow.StartAnimation(h!("Opacity"), &anim)
        })();
    }

    /// Starts any unsynced close transition and reports `true` once the closing
    /// animation has finished and the HWND can be hidden.
    pub fn check_close_done(
        &mut self,
        anim: &DrawerAnimator,
        slide_dp: (f32, f32),
        scale: f32,
    ) -> bool {
        if !anim.is_open_intent() && self.synced_gen != anim.generation() {
            self.sync_animation(anim, slide_dp, scale);
        }
        self.close_deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// True only while a close animation still needs a completion tick.
    /// Open and resting states animate purely on DWM with zero timer ticks.
    pub fn needs_tick(&self, anim: &DrawerAnimator) -> bool {
        !anim.is_open_intent()
            && (self.synced_gen != anim.generation() || self.close_deadline.is_some())
    }

    /// Hides the visual tree, frees the drawing surface, and trims WARP memory.
    pub fn hide(&mut self, anim: &DrawerAnimator) {
        self.hide_static();
        self.synced_gen = anim.generation();
    }

    /// Hides a composed surface that does not use [`DrawerAnimator`].
    pub fn hide_static(&mut self) {
        let _ = self.root.SetIsVisible(false);
        let _ = self.brush.SetSurface(None);
        if let Some(hl) = self.highlight.as_mut() {
            hl.at = None;
            hl.squeezed_px = 0.0;
            let _ = hl.visual.SetOpacity(0.0);
        }
        if let Some(prev) = self.bloom.take()
            && let Ok(kids) = self.body.Children()
        {
            let _ = kids.Remove(&prev);
        }
        if let Some((v, _)) = self.caret.as_ref() {
            let _ = v.SetIsVisible(false);
        }
        self.set_marquee(None, false);
        self.texts.clear();
        let _ = self.remove_flipbook();
        let _ = self.ambient_glow.SetIsVisible(false);
        let _ = put(&self.ambient_glow, h!("Opacity"), 0.0);
        self.ambient_glow_visible = false;
        self.ambient_glow_size = None;
        self.ambient_glow_opacity = 0.0;
        self.pressed = false;
        if let Some(m) = self.pill_morph.as_mut() {
            m.settle_deadline = None;
        }
        self.drop_shrink_tail();
        self.attached_morph = None;
        self.surface = None;
        self.surface_size = (0, 0);
        self.backdrop_key = None;
        self.wallpaper_mode = false;
        self.close_deadline = None;
        self.last_window_rect = None;
        self.gfx.trim();
        trim_process_heap();
    }
}

pub(crate) unsafe extern "system" fn edge_glow_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Click-through radial light pulse shown at a screen edge hover point
/// (adapted from Smooth's `play::Touch`).
pub struct EdgeTouchGlow {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    visual: SpriteVisual,
    color: Option<[u8; 4]>,
    size_px: f32,
}

impl EdgeTouchGlow {
    pub fn new() -> Result<Self> {
        let gfx = current_gfx()
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(edge_glow_wndproc),
            hInstance: instance,
            lpszClassName: EDGE_GLOW_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_NOREDIRECTIONBITMAP,
                EDGE_GLOW_CLASS,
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
        let c = &gfx.compositor;
        let target = unsafe {
            c.cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        let visual = c.CreateSpriteVisual()?;
        visual.SetOpacity(0.0)?;
        target.SetRoot(&visual)?;
        Ok(Self {
            hwnd,
            _target: target,
            visual,
            color: None,
            size_px: 0.0,
        })
    }

    pub fn pulse_at(&mut self, screen_x: i32, screen_y: i32, size_px: f32, color_bgra: [u8; 4]) {
        let dur = current_motion().edge_touch();
        if dur.is_zero() || size_px <= 2.0 {
            return;
        }
        let Ok(c) = self.visual.Compositor() else {
            return;
        };
        if self.color != Some(color_bgra) {
            self.color = Some(color_bgra);
            if let Ok(brush) = c.CreateRadialGradientBrush() {
                let [b, g, r, a] = color_bgra;
                let alpha = a.max(200);
                for (at, k) in [(0.0, 1.0f32), (0.35, 0.62), (0.7, 0.18), (1.0, 0.0)] {
                    let stop = [b, g, r, (f32::from(alpha) * k).round() as u8];
                    if let Ok(stops) = brush.ColorStops()
                        && let Ok(gs) =
                            c.CreateColorGradientStopWithOffsetAndColor(at, ui_color_bgra(stop))
                    {
                        let _ = stops.Append(&gs);
                    }
                }
                let _ = self.visual.SetBrush(&brush);
            }
        }
        if (self.size_px - size_px).abs() > 0.5 {
            self.size_px = size_px;
            let _ = self.visual.SetSize(Vector2 {
                X: size_px,
                Y: size_px,
            });
            let _ = self.visual.SetCenterPoint(Vector3 {
                X: size_px * 0.5,
                Y: size_px * 0.5,
                Z: 0.0,
            });
        }
        let s = size_px.round() as i32;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
                screen_x - s / 2,
                screen_y - s / 2,
                s,
                s,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        if let Ok(op) = c.CreateScalarKeyFrameAnimation() {
            let _ = op.InsertKeyFrame(0.0, 0.0);
            let _ = op.InsertKeyFrame(0.16, 0.55);
            let _ = op.InsertKeyFrame(1.0, 0.0);
            let _ = op.SetDuration(span(dur));
            let _ = self.visual.StartAnimation(h!("Opacity"), &op);
        }
        if let Ok(scale_anim) = c.CreateScalarKeyFrameAnimation()
            && let Ok(ef) = ease(&c)
        {
            let _ = scale_anim.InsertKeyFrame(0.0, 0.6);
            let _ = scale_anim.InsertKeyFrameWithEasingFunction(1.0, 1.0, &ef);
            let _ = scale_anim.SetDuration(span(dur));
            let _ = self.visual.StartAnimation(h!("Scale.X"), &scale_anim);
            let _ = self.visual.StartAnimation(h!("Scale.Y"), &scale_anim);
        }
    }
}

impl Drop for EdgeTouchGlow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Click-through GPU hollow focus ring that springs from the previously focused
/// window rectangle to the newly focused window rectangle and fades seamlessly
/// onto the native `DWMWA_BORDER_COLOR` with zero permanent overlay overdraw.
pub struct FocusGlide {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    shape_visual: ShapeVisual,
    geo: CompositionRoundedRectangleGeometry,
    shape: CompositionSpriteShape,
    color: Option<[u8; 4]>,
    deadline: Option<Instant>,
}

impl FocusGlide {
    pub fn new() -> Result<Self> {
        let gfx = current_gfx()
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(edge_glow_wndproc),
            hInstance: instance,
            lpszClassName: FOCUS_GLIDE_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_NOREDIRECTIONBITMAP,
                FOCUS_GLIDE_CLASS,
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
        let c = &gfx.compositor;
        let target = unsafe {
            c.cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        let root = c.CreateContainerVisual()?;
        root.SetOpacity(0.0)?;
        root.SetIsVisible(false)?;
        target.SetRoot(&root)?;

        let shape_visual = c.CreateShapeVisual()?;
        let geo = c.CreateRoundedRectangleGeometry()?;
        let shape = c.CreateSpriteShapeWithGeometry(&geo)?;
        shape_visual.Shapes()?.Append(&shape)?;
        root.Children()?.InsertAtTop(&shape_visual)?;

        Ok(Self {
            hwnd,
            _target: target,
            root,
            shape_visual,
            geo,
            shape,
            color: None,
            deadline: None,
        })
    }

    pub fn is_animating(&self) -> bool {
        self.deadline.is_some()
    }

    /// Steps the completion timer and hides the overlay once faded out.
    pub fn step(&mut self) -> bool {
        let Some(deadline) = self.deadline else {
            return false;
        };
        if Instant::now() >= deadline {
            self.deadline = None;
            let _ = self.root.SetIsVisible(false);
            let _ = self.root.SetOpacity(0.0);
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                    self.hwnd,
                    windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
                );
            }
            return false;
        }
        true
    }

    pub fn glide(
        &mut self,
        from: RECT,
        to: RECT,
        radius_px: f32,
        thickness_px: f32,
        color_bgra: [u8; 4],
    ) {
        if !animations_enabled() || from == to {
            return;
        }
        let pad = thickness_px.max(2.0).ceil() as i32 + 4;
        let left = from.left.min(to.left) - pad;
        let top = from.top.min(to.top) - pad;
        let right = from.right.max(to.right) + pad;
        let bottom = from.bottom.max(to.bottom) + pad;
        let w = right - left;
        let h = bottom - top;
        if w <= 0 || h <= 0 || w > 8000 || h > 8000 {
            return;
        }
        let Ok(c) = self.root.Compositor() else {
            return;
        };
        if self.color != Some(color_bgra) {
            self.color = Some(color_bgra);
            if let Ok(brush) = c.CreateColorBrushWithColor(ui_color_bgra(color_bgra)) {
                let _ = self.shape.SetStrokeBrush(&brush);
            }
        }
        let stroke = thickness_px.max(1.5);
        let _ = self.shape.SetStrokeThickness(stroke);
        let size = Vector2 {
            X: w as f32,
            Y: h as f32,
        };
        let _ = self.root.SetSize(size);
        let _ = self.shape_visual.SetSize(size);
        let r = radius_px.max(0.0);
        let _ = self.geo.SetCornerRadius(Vector2 { X: r, Y: r });

        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
                left,
                top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        let _ = self.root.SetIsVisible(true);

        let fx = (from.left - left) as f32;
        let fy = (from.top - top) as f32;
        let fw = (from.right - from.left).max(1) as f32;
        let fh = (from.bottom - from.top).max(1) as f32;
        let tx = (to.left - left) as f32;
        let ty = (to.top - top) as f32;
        let tw = (to.right - to.left).max(1) as f32;
        let th = (to.bottom - to.top).max(1) as f32;

        let spring = current_motion().follow();
        let _ = animate_obj_axis(&c, &self.geo, h!("Offset.X"), fx, tx, 0.0, spring);
        let _ = animate_obj_axis(&c, &self.geo, h!("Offset.Y"), fy, ty, 0.0, spring);
        let _ = animate_obj_axis(&c, &self.geo, h!("Size.X"), fw, tw, 0.0, spring);
        let _ = animate_obj_axis(&c, &self.geo, h!("Size.Y"), fh, th, 0.0, spring);

        let dur = Duration::from_millis(320);
        let _ = fade_from(&self.root, Some(0.95), 0.0, dur);
        self.deadline = Some(Instant::now() + dur);
    }
}

impl Drop for FocusGlide {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Stacks `frames` top-to-bottom: frame `i` starts at `y = i * frame_h`.
/// Returns `(width, frame_h, count, pixels)`, or `None` for an empty clip or
/// frames whose size differs from the first.
fn stack_frames<'a>(
    frames: impl IntoIterator<Item = &'a FrameBuffer>,
) -> Option<(i32, i32, usize, Vec<u8>)> {
    let mut frames = frames.into_iter();
    let first = frames.next()?;
    let w = i32::try_from(first.width).ok()?;
    let h = i32::try_from(first.height).ok()?;
    let frame_bytes = first.pixels_pbgra.len();
    if w <= 0 || h <= 0 || frame_bytes != (w as usize * h as usize * 4) {
        return None;
    }
    let mut pixels =
        Vec::with_capacity(frame_bytes.saturating_mul(frames.size_hint().0.saturating_add(1)));
    pixels.extend_from_slice(&first.pixels_pbgra);
    let mut count = 1usize;
    for frame in frames {
        if (frame.width, frame.height, frame.pixels_pbgra.len())
            != (first.width, first.height, frame_bytes)
        {
            return None;
        }
        pixels.extend_from_slice(&frame.pixels_pbgra);
        count = count.checked_add(1)?;
    }
    h.checked_mul(i32::try_from(count).ok()?)?;
    Some((w, h, count, pixels))
}

/// Uploads premultiplied BGRA pixels into a `CompositionDrawingSurface`.
pub(crate) fn upload_surface_pixels(
    surface: &CompositionDrawingSurface,
    w: i32,
    h: i32,
    pixels: &[u8],
) -> Result<()> {
    let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
    let mut at = POINT::default();
    unsafe {
        let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut at)?;
        dc.SetDpi(96.0, 96.0);
        let bitmap = dc.CreateBitmap(
            D2D_SIZE_U {
                width: w as u32,
                height: h as u32,
            },
            Some(pixels.as_ptr().cast()),
            (w as u32) * 4,
            &D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            },
        );
        dc.Clear(None);
        if let Ok(bitmap) = bitmap {
            let dst = D2D_RECT_F {
                left: at.x as f32,
                top: at.y as f32,
                right: (at.x + w) as f32,
                bottom: (at.y + h) as f32,
            };
            dc.DrawBitmap(
                &bitmap,
                Some(&dst),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
                None,
            );
        }
        interop.EndDraw()?;
    }
    Ok(())
}

/// Generates Smooth's two-layer SDF shadow texture (wide cubic falloff plus
/// tight contact shadow) in premultiplied BGRA.
fn shadow_pixels(n: u32, reach: f32, corner: f32, strength: f32) -> Vec<u8> {
    let half = n as f32 * 0.5;
    let edge = half - reach;
    let mut out = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (px, py) = ((x as f32 + 0.5 - half).abs(), (y as f32 + 0.5 - half).abs());
            let (qx, qy) = (px - edge + corner, py - edge + corner);
            let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - corner;
            let soft = (1.0 - (d / reach + 0.12).clamp(0.0, 1.0)).powi(3) * 0.62;
            let tight = (1.0 - (d / (reach * 0.22)).clamp(0.0, 1.0)).powi(2) * 0.30;
            let a = ((soft + tight) * strength).clamp(0.0, 1.0);
            out.extend_from_slice(&[0, 0, 0, (a * 255.0).round() as u8]);
        }
    }
    out
}

/// Computes `(rest_seconds, travel_seconds)` for a GPU marquee scroll cycle.
fn marquee_timings(stride_px: f32, scale: f32) -> (f32, f32) {
    let dp = stride_px / scale.max(0.5);
    let rest_s = 2.5;
    let travel_s = (dp / 34.0).max(1.5);
    (rest_s, travel_s)
}

fn animate_obj_axis(
    c: &Compositor,
    obj: &impl Interface,
    prop: &HSTRING,
    from: f32,
    to: f32,
    velocity: f32,
    spring: Option<Spring>,
) -> Result<()> {
    let obj: windows::UI::Composition::CompositionObject = obj.cast()?;
    match spring {
        Some(s) if (from - to).abs() > 0.001 || velocity.abs() > 0.05 => {
            let anim = c.CreateSpringScalarAnimation()?;
            anim.SetDampingRatio(s.zeta)?;
            anim.SetPeriod(span(s.period()))?;
            anim.SetInitialValue(&single(from)?)?;
            anim.SetInitialVelocity(velocity)?;
            anim.SetFinalValue(&single(to)?)?;
            obj.StartAnimation(prop, &anim)
        }
        _ => put(&obj, prop, to),
    }
}

/// Converts normalized spring progress/velocity into physical-pixel axis endpoints.
fn slide_endpoints(
    progress: f32,
    target: f32,
    velocity: f32,
    slide_dp: f32,
    scale: f32,
) -> (f32, f32, f32) {
    let slide_px = slide_dp * scale;
    let start = (1.0 - progress) * slide_px;
    let end = (1.0 - target) * slide_px;
    let vel = -velocity * slide_px;
    (start, end, vel)
}

/// Maps normalized spring progress/velocity into subtle pop-in/out scale endpoints.
fn scale_endpoints(progress: f32, target: f32, velocity: f32) -> (f32, f32, f32) {
    let span = 1.0 - SCALE_CLOSED;
    (
        SCALE_CLOSED + span * progress,
        SCALE_CLOSED + span * target,
        span * velocity,
    )
}

/// The slide that takes a panel of `size_dp` fully behind the frame `gap_dp`
/// away, on the side `slide_dp` points to.
fn full_slide(slide_dp: (f32, f32), size_dp: (f32, f32), gap_dp: f32) -> (f32, f32) {
    if slide_dp.0 != 0.0 {
        ((size_dp.0 + gap_dp).copysign(slide_dp.0), 0.0)
    } else {
        (0.0, (size_dp.1 + gap_dp).copysign(slide_dp.1))
    }
}

/// Derives the edge anchor point (physical pixels) from `slide_dp` so panels
/// scale out of the edge they emerge from.
fn slide_anchor(slide_dp: (f32, f32), size: (f32, f32)) -> (f32, f32) {
    if slide_dp.0 < 0.0 {
        (0.0, size.1 * 0.5)
    } else if slide_dp.0 > 0.0 {
        (size.0, size.1 * 0.5)
    } else if slide_dp.1 < 0.0 {
        (size.0 * 0.5, 0.0)
    } else if slide_dp.1 > 0.0 {
        (size.0 * 0.5, size.1)
    } else {
        (size.0 * 0.5, size.1 * 0.5)
    }
}

/// Bounded scale ratio for attached-island spring morphs so concave top fillets
/// stay crisp while still giving tactile spring motion.
#[cfg(test)]
fn clamped_morph_scale(old: f32, new: f32) -> f32 {
    if new <= 0.0 || old <= 0.0 {
        return 1.0;
    }
    (old / new).clamp(0.82, 1.14)
}

fn drive_prop(
    c: &Compositor,
    props: &CompositionPropertySet,
    name: &HSTRING,
    anim: &mut Animated,
    target: f32,
    spring: Option<Spring>,
    now: Instant,
) -> Result<()> {
    let from = anim.at(now).0;
    let vel = anim.go(now, target, spring);
    match spring {
        Some(s) if !anim.settled(now) => {
            let a = c.CreateSpringScalarAnimation()?;
            a.SetDampingRatio(s.zeta)?;
            a.SetPeriod(span(s.period()))?;
            a.SetInitialValue(&single(from)?)?;
            a.SetInitialVelocity(vel)?;
            a.SetFinalValue(&single(target)?)?;
            props.StartAnimation(name, &a)
        }
        _ => {
            props.InsertScalar(name, target)?;
            put(props, name, target)
        }
    }
}

fn spring_to(obj: &impl Interface, prop: &HSTRING, to: f32, s: Spring) -> Result<()> {
    let obj: windows::UI::Composition::CompositionObject = obj.cast()?;
    obj.StartAnimation(prop, &spring_from_here(&obj, to, s)?)
}

/// Like [`spring_to`], but pushed off at `velocity` per second.
fn spring_kick(
    obj: &impl Interface,
    prop: &HSTRING,
    to: f32,
    velocity: f32,
    s: Spring,
) -> Result<()> {
    let obj: windows::UI::Composition::CompositionObject = obj.cast()?;
    let a = spring_from_here(&obj, to, s)?;
    a.SetInitialVelocity(velocity)?;
    obj.StartAnimation(prop, &a)
}

/// A spring without a start value, which begins wherever the property is.
fn spring_from_here(
    obj: &windows::UI::Composition::CompositionObject,
    to: f32,
    s: Spring,
) -> Result<windows::UI::Composition::SpringScalarNaturalMotionAnimation> {
    let a = obj.Compositor()?.CreateSpringScalarAnimation()?;
    a.SetDampingRatio(s.zeta)?;
    a.SetPeriod(span(s.period()))?;
    a.SetFinalValue(&single(to)?)?;
    Ok(a)
}

fn animate_axis(
    c: &Compositor,
    visual: &ContainerVisual,
    prop: &HSTRING,
    from: f32,
    to: f32,
    velocity: f32,
    spring: Option<Spring>,
) -> Result<()> {
    match spring {
        Some(s) if (from - to).abs() > 0.001 || velocity.abs() > 0.05 => {
            let anim = c.CreateSpringScalarAnimation()?;
            anim.SetDampingRatio(s.zeta)?;
            anim.SetPeriod(span(s.period()))?;
            anim.SetInitialValue(&single(from)?)?;
            anim.SetInitialVelocity(velocity)?;
            anim.SetFinalValue(&single(to)?)?;
            visual.StartAnimation(prop, &anim)
        }
        _ => put(visual, prop, to),
    }
}

pub(crate) fn fade_from(
    visual: &impl Interface,
    from: Option<f32>,
    to: f32,
    duration: Duration,
) -> Result<()> {
    let visual: Visual = visual.cast()?;
    if duration.is_zero() {
        visual.SetOpacity(to)?;
        return put(&visual, h!("Opacity"), to);
    }
    let c = visual.Compositor()?;
    let anim = c.CreateScalarKeyFrameAnimation()?;
    if let Some(f) = from {
        anim.InsertKeyFrame(0.0, f)?;
    }
    anim.InsertKeyFrameWithEasingFunction(1.0, to, &ease(&c)?)?;
    anim.SetDuration(span(duration))?;
    anim.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay)?;
    visual.StartAnimation(h!("Opacity"), &anim)
}

/// Keeps `visual` clear for `wait`, then fades it in.
pub(crate) fn fade_in_after(
    visual: &impl Interface,
    wait: Duration,
    duration: Duration,
) -> Result<()> {
    let total = wait + duration;
    if total.is_zero() {
        return Ok(());
    }
    let visual: Visual = visual.cast()?;
    let c = visual.Compositor()?;
    let anim = c.CreateScalarKeyFrameAnimation()?;
    anim.InsertKeyFrame(0.0, 0.0)?;
    anim.InsertKeyFrame(wait.as_secs_f32() / total.as_secs_f32(), 0.0)?;
    anim.InsertKeyFrameWithEasingFunction(1.0, 1.0, &ease(&c)?)?;
    anim.SetDuration(span(total))?;
    visual.StartAnimation(h!("Opacity"), &anim)
}

/// Sets a property immediately via a 1 ms keyframe animation so an interrupted
/// compositor animation cannot be silently skipped (technique from Smooth).
fn put(obj: &impl Interface, name: &HSTRING, value: f32) -> Result<()> {
    let obj: windows::UI::Composition::CompositionObject = obj.cast()?;
    let anim = obj.Compositor()?.CreateScalarKeyFrameAnimation()?;
    anim.InsertKeyFrame(0.0, value)?;
    anim.InsertKeyFrame(1.0, value)?;
    anim.SetDuration(span(Duration::from_millis(1)))?;
    obj.StartAnimation(name, &anim)
}

fn ease(c: &Compositor) -> Result<CubicBezierEasingFunction> {
    c.CreateCubicBezierEasingFunction(Vector2 { X: 0.16, Y: 1.0 }, Vector2 { X: 0.3, Y: 1.0 })
}

fn single(v: f32) -> Result<IReference<f32>> {
    PropertyValue::CreateSingle(v)?.cast()
}

fn span(d: Duration) -> TimeSpan {
    TimeSpan {
        Duration: (d.as_nanos() / 100) as i64,
    }
}

fn ui_color_bgra([b, g, r, a]: [u8; 4]) -> UiColor {
    UiColor {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

fn windows_transparency_enabled() -> bool {
    let mut val = 1u32;
    let mut bytes = size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut val).cast()),
            Some(&mut bytes),
        )
    }
    .is_ok();
    !ok || val != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_converts_duration_to_100ns_ticks() {
        assert_eq!(span(Duration::from_millis(1)).Duration, 10_000);
        assert_eq!(span(Duration::from_millis(140)).Duration, 1_400_000);
        assert_eq!(span(Duration::from_secs(1)).Duration, 10_000_000);
    }

    #[test]
    fn ui_color_converts_bgra_order() {
        let c = ui_color_bgra([10, 20, 30, 255]);
        assert_eq!((c.R, c.G, c.B, c.A), (30, 20, 10, 255));
    }

    #[test]
    fn slide_endpoints_maps_progress_and_velocity_to_pixels() {
        // Opening from closed (progress=0, target=1, slide=20dp, scale=1.5 -> 30px to 0px).
        let (x0, x1, vx) = slide_endpoints(0.0, 1.0, 0.0, 20.0, 1.5);
        assert_eq!((x0, x1, vx), (30.0, 0.0, 0.0));

        // Closing mid-flight with positive open velocity negates velocity in offset space.
        let (y0, y1, vy) = slide_endpoints(0.5, 0.0, 4.0, -20.0, 2.0);
        assert_eq!(y0, -20.0);
        assert_eq!(y1, -40.0);
        assert_eq!(vy, 160.0);
    }

    #[test]
    fn full_slide_hides_the_panel_behind_its_own_edge() {
        let size = (240.0, 180.0);
        assert_eq!(full_slide((-12.0, 0.0), size, 8.0), (-248.0, 0.0));
        assert_eq!(full_slide((20.0, 0.0), size, 8.0), (248.0, 0.0));
        assert_eq!(full_slide((0.0, -20.0), size, 6.0), (0.0, -186.0));
        assert_eq!(full_slide((0.0, 20.0), size, 6.0), (0.0, 186.0));
    }

    #[test]
    fn scale_and_anchor_endpoints_match_slide_direction() {
        let (s0, s1, sv) = scale_endpoints(0.0, 1.0, 0.0);
        assert!((s0 - SCALE_CLOSED).abs() < 1e-6);
        assert!((s1 - 1.0).abs() < 1e-6);
        assert_eq!(sv, 0.0);

        assert_eq!(slide_anchor((-12.0, 0.0), (240.0, 180.0)), (0.0, 90.0));
        assert_eq!(slide_anchor((20.0, 0.0), (240.0, 180.0)), (240.0, 90.0));
        assert_eq!(slide_anchor((0.0, -20.0), (240.0, 180.0)), (120.0, 0.0));
        assert_eq!(slide_anchor((0.0, 20.0), (240.0, 180.0)), (120.0, 180.0));

        assert!((clamped_morph_scale(100.0, 400.0) - 0.82).abs() < 1e-6);
        assert!((clamped_morph_scale(400.0, 100.0) - 1.14).abs() < 1e-6);
        assert!((clamped_morph_scale(200.0, 200.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn marquee_timings_scale_with_stride() {
        let (rest_short, travel_short) = marquee_timings(100.0, 1.0);
        let (rest_long, travel_long) = marquee_timings(400.0, 1.0);
        assert!(rest_short > 0.0 && travel_short >= 1.5);
        assert_eq!(rest_short, rest_long);
        assert!(travel_long > travel_short);
        let frac = rest_long / (rest_long + travel_long);
        assert!(frac > 0.0 && frac < 1.0);
    }

    #[test]
    fn shadow_pixels_darkens_center_and_fades_to_zero_at_border() {
        let n = 64u32;
        let px = shadow_pixels(n, 16.0, 12.0, 0.58);
        assert_eq!(px.len(), (n * n * 4) as usize);
        let alpha = |x: u32, y: u32| px[((y * n + x) * 4 + 3) as usize];
        assert!(alpha(n / 2, n / 2) > 80, "interior should carry shadow");
        assert_eq!(alpha(0, 0), 0, "outer corner must be fully transparent");
        assert_eq!(alpha(n / 2, 0), 0, "outer top edge must be transparent");
    }

    #[test]
    fn stack_frames_places_frame_i_at_row_i_times_height() {
        let mut frames = Vec::new();
        for i in 0..3u8 {
            let mut f = FrameBuffer::default();
            f.resize_cleared(2, 3, 1.0);
            for px in f.pixels_pbgra.chunks_exact_mut(4) {
                px.copy_from_slice(&[i, i, i, 255]);
            }
            frames.push(f);
        }
        let (w, h, count, pixels) = stack_frames(frames.iter()).unwrap();
        assert_eq!((w, h, count), (2, 3, 3));
        assert_eq!(pixels.len(), 2 * 3 * 3 * 4);
        for (i, f) in frames.iter().enumerate() {
            let start = i * 3 * 2 * 4;
            assert_eq!(
                &pixels[start..start + f.pixels_pbgra.len()],
                &f.pixels_pbgra[..]
            );
        }
        assert_eq!(stack_frames(std::iter::empty()), None);
        let mut mismatched = FrameBuffer::default();
        mismatched.resize_cleared(3, 3, 1.0);
        assert_eq!(stack_frames([&frames[0], &mismatched].into_iter()), None);
    }
}

#[cfg(test)]
mod attached_morph_tests {
    use super::{ShapeSize, shrink_canvas};

    fn shape(w: f32, h: f32, r: f32) -> ShapeSize {
        ShapeSize { w, h, r }
    }

    #[test]
    fn an_interrupted_shrink_goes_by_the_size_on_screen() {
        let (alert, clock, media) = (
            shape(380.0, 58.0, 22.0),
            shape(108.0, 30.0, 15.0),
            shape(260.0, 30.0, 15.0),
        );
        assert!(alert.shrinks_to(clock));
        assert!(!clock.shrinks_to(alert));
        assert!(!clock.shrinks_to(clock));
        // Alert to clock, stopped on the way by a song.
        assert!(shape(300.0, 45.0, 19.0).shrinks_to(media), "still larger");
        assert!(!shape(180.0, 36.0, 17.0).shrinks_to(media), "has to grow");
    }

    #[test]
    fn the_old_picture_shrinks_onto_the_new_one() {
        let (old, new) = (shape(380.0, 58.0, 22.0), shape(108.0, 30.0, 15.0));
        assert_eq!(
            old.clip_in(380.0, 10.0),
            [10.0, -22.0, 360.0, 80.0, 22.0, 22.0]
        );
        // Ends centred, as large as the new shape between its corners.
        assert_eq!(
            new.clip_in(380.0, 10.0),
            [146.0, -15.0, 88.0, 45.0, 15.0, 15.0]
        );
        assert_eq!(shrink_canvas(old, (108, 30)), (380, 58));
        let odd = shrink_canvas(shape(200.3, 40.2, 18.0), (109, 30));
        assert_eq!(odd, (201, 41));
        assert_eq!((odd.0 - 109) % 2, 0, "whole pixels on both sides");
    }
}
