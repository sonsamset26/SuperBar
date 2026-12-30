//! Independent top-level Win32 window for SuperBar Settings.
//!
//! Runs in-process with the shell (zero IPC, instant live updates) using a real `WS_EX_APPWINDOW`
//! window (no `WS_EX_TOPMOST`) so it appears on the taskbar & Alt+Tab, supports minimize/restore,
//! and never auto-hides when clicking other apps or opening Start/Clock/Widgets.

use crate::state::{Page, State, What};
use crate::surface::{Cx, Place, Surface};
use crate::ui::{Ctx, Spot};
use crate::views;
use crate::win;
use smooth_compose::parts::Lens;
use smooth_compose::{Backdrop, Gfx, GlassStyle};
use smooth_core::{rect, Rect};
use smooth_motion::Motion;
use std::rc::Rc;
use std::time::Instant;
use windows::core::{Interface, Result};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::UI::Composition::ContainerVisual;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows_numerics::Vector2;

pub struct SettingsWindow {
    pub hwnd: isize,
    pub monitor: isize,
    pub page: Page,
    pub scale: f32,
    pub origin: (i32, i32),
    pub size: (f32, f32),
    pub ctx: Ctx,
    gfx: Rc<Gfx>,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    lens: Lens,
    style: GlassStyle,
    pub surface: Surface,
    pub hover: Option<Place>,
    pub held: bool,
}

impl SettingsWindow {
    pub fn open(gfx: Rc<Gfx>, st: &State, motion: Motion, monitor: isize, scale: f32, mon_rect: (i32, i32, i32, i32), page: Page) -> Result<Self> {
        let (mx, my, mw, mh) = mon_rect;
        let ctx = Ctx { apps: 0, monitor, w: mw as f32 / scale, h: mh as f32 / scale };
        let size = views::size(st, &gfx.shared, ctx, &What::Settings(page));
        let pw = (size.0 * scale).round().max(1.0) as i32;
        let ph = (size.1 * scale).round().max(1.0) as i32;
        let ox = mx + ((mw - pw) / 2 + (st.settings_at.0 * scale).round() as i32).clamp(0, (mw - pw).max(0));
        let oy = my + ((mh - ph) / 2 + (st.settings_at.1 * scale).round() as i32).clamp(0, (mh - ph).max(0));

        let hwnd = win::settings_window(ox, oy, pw, ph, "Cài đặt SuperBar")?;
        let interop: ICompositorDesktopInterop = gfx.compositor.cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(smooth_platform::util::hwnd(hwnd), false) }.inspect_err(|_| win::destroy(hwnd))?;
        let root = gfx.compositor.CreateContainerVisual()?;
        root.SetSize(Vector2 { X: pw as f32, Y: ph as f32 })?;
        target.SetRoot(&root)?;

        let lens = Lens::new(&gfx)?;
        let backdrop = Self::backdrop(st);
        let style = GlassStyle::new(&gfx, backdrop, scale, (0.0, 0.0), (0.0, 0.0))?;
        let cx = Cx { gfx: &gfx, st, motion, ctx, scale, lens: &lens };
        let r = rect(0.0, 0.0, size.0, size.1);
        let what = What::Settings(page);
        let surface = Surface::new(&cx, &style, (pw as f32, ph as f32), &what, r, (0.5, 0.5))?;
        surface.glass.show()?;
        root.Children()?.InsertAtTop(&surface.glass.root)?;

        Ok(Self { hwnd, monitor, page, scale, origin: (ox, oy), size, ctx, gfx, _target: target, _root: root, lens, style, surface, hover: None, held: false })
    }

    fn backdrop(st: &State) -> Backdrop {
        if st.contrast.is_none() && st.look.transparency && st.cfg.look.glass == smooth_core::config::Glass::Live && !st.saving() {
            Backdrop::Live
        } else {
            Backdrop::Solid
        }
    }

    pub fn restore_and_focus(&self) {
        win::restore_and_focus(self.hwnd);
    }

    pub fn move_to(&mut self, x: i32, y: i32) {
        self.origin = (x, y);
        win::move_win(self.hwnd, x, y);
    }

    pub fn local(&self, sx: i32, sy: i32) -> (f32, f32) {
        ((sx - self.origin.0) as f32 / self.scale, (sy - self.origin.1) as f32 / self.scale)
    }

    pub fn hit(&self, lx: f32, ly: f32) -> Option<Place> {
        self.surface.page.hit(lx, ly)
    }

    pub fn spot(&self, p: Place) -> Option<(&Spot, Rect)> {
        Some((self.surface.page.spot(p)?, self.surface.page.place(p)?))
    }

    pub fn edge(&self, lx: f32, ly: f32) -> Option<f32> {
        self.surface.page.edge(lx, ly)
    }

    pub fn update(&mut self, st: &State, motion: Motion, page: Page, dirty: u32) -> Result<()> {
        self.page = page;
        let what = What::Settings(page);
        let r = rect(0.0, 0.0, self.size.0, self.size.1);
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        self.surface.update(&cx, &what, r, dirty, None)
    }

    pub fn restyle(&mut self, st: &State, motion: Motion) -> Result<()> {
        self.style = GlassStyle::new(&self.gfx, Self::backdrop(st), self.scale, (0.0, 0.0), (0.0, 0.0))?;
        self.surface.glass.style(&self.style, &st.pal)?;
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        let what = What::Settings(self.page);
        let r = rect(0.0, 0.0, self.size.0, self.size.1);
        self.surface.update(&cx, &what, r, views::topic::ALL, None)
    }

    pub fn set_hover(&mut self, st: &State, motion: Motion, lx: f32, ly: f32) -> Option<Place> {
        let now = self.hit(lx, ly);
        let text = now.and_then(|p| self.spot(p)).is_some_and(|(s, _)| matches!(s.act, crate::state::Act::Field(_)));
        win::text_cursor(text);
        let on_edge = self.edge(lx, ly).is_some();
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        if self.held != on_edge {
            self.held = on_edge;
            let _ = self.surface.page.hold(&cx, on_edge);
        }
        if self.hover != now {
            self.hover = now;
            let _ = self.surface.page.hover(&cx, now);
        }
        now
    }

    pub fn clear_hover(&mut self, st: &State, motion: Motion) {
        win::text_cursor(false);
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        if self.held {
            self.held = false;
            let _ = self.surface.page.hold(&cx, false);
        }
        if self.hover.take().is_some() {
            let _ = self.surface.page.hover(&cx, None);
        }
    }

    pub fn scroll(&mut self, st: &State, motion: Motion, lx: f32, ly: f32, wheel: win::Wheel) {
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        let what = What::Settings(self.page);
        let _ = self.surface.page.scroll(&cx, &what, Some((lx, ly)), wheel);
    }

    pub fn drag_scroll(&mut self, st: &State, motion: Motion, top: f32) {
        let cx = Cx { gfx: &self.gfx, st, motion, ctx: self.ctx, scale: self.scale, lens: &self.lens };
        let what = What::Settings(self.page);
        let _ = self.surface.page.drag(&cx, &what, top);
    }

    pub fn tick(&mut self, now: Instant) -> Option<Instant> {
        self.surface.tick(now)
    }

    pub fn edit_rect(&self, f: crate::state::Field) -> Option<(Rect, f32)> {
        self.surface.page.edit(f)
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        let _ = self._target.SetRoot(None);
        win::destroy(self.hwnd);
    }
}
