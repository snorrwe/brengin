use crate::{
    DeltaTime, KeyBoardInputs, MouseInputs, Plugin, Stage, Tick, Timer,
    assets::{self, Assets, AssetsPlugin, Handle, WeakHandle},
    color::Color,
};
use crate::{HashMap, HashSet};

pub mod color_rect_pipeline;
pub mod rect;
pub mod text;
pub mod text_rect_pipeline;
pub mod textured_rect_pipeline;
pub mod window_order;

pub use clipboard_rs;

#[cfg(test)]
mod tests;

use std::{
    any::TypeId,
    cell::RefCell,
    ffi::c_void,
    fmt::Display,
    hash::Hash,
    mem,
    ops::{Deref, DerefMut, RangeBounds},
    ptr::NonNull,
    time::Duration,
};

use cecs::{prelude::*, query_collection};
use clipboard_rs::Clipboard;
use glam::IVec2;
use image::DynamicImage;
use text_rect_pipeline::DrawTextRect;
use textured_rect_pipeline::DrawTextureRect;
use window_order::{WindowOrder, layer_in_band, next_base};
use winit::{
    dpi::PhysicalPosition,
    event::{MouseButton, MouseScrollDelta},
    keyboard::KeyCode,
};

use {
    color_rect_pipeline::DrawColorRect,
    rect::UiRect,
    text::{OwnedTypeFace, TextDrawResponse},
};

#[derive(Debug, Default)]
pub struct UiDebug {
    pub enable: bool,
}

pub struct UiPlugin;

fn update_ui_inputs(mut inputs: ResMut<UiInputs>, mut next: ResMut<NextUiInputs>) {
    *inputs = mem::take(&mut next.0);
}

impl Plugin for UiPlugin {
    fn build(self, app: &mut crate::App) {
        app.add_plugin(color_rect_pipeline::UiColorRectPlugin);
        app.add_plugin(text_rect_pipeline::UiTextRectPlugin);
        app.add_plugin(textured_rect_pipeline::UiTextureRectPlugin);
        app.require_plugin(AssetsPlugin::<OwnedTypeFace>::default());
        app.require_plugin(AssetsPlugin::<ShapingResult>::default());
        app.require_plugin(AssetsPlugin::<DynamicImage>::default());

        app.insert_resource(UiState::new());
        app.insert_resource(UiIds::default());
        app.insert_resource(NextUiIds(Default::default()));
        app.insert_resource(TextTextureCache::default());
        app.insert_resource(UiMemory::default());
        app.insert_resource(UiInputs::default());
        app.insert_resource(NextUiInputs::default());
        match clipboard_rs::ClipboardContext::new() {
            Ok(ctx) => {
                app.insert_resource(ctx);
            }
            Err(_err) => {
                #[cfg(feature = "tracing")]
                tracing::error!(err=?_err, "Failed to initialize clipboard");
            }
        }

        if app.get_resource::<Theme>().is_none() {
            app.insert_resource(Theme::default());
        }

        app.with_stage(Stage::PreUpdate, |s| {
            s.add_system(begin_frame);
        });
        app.with_stage(Stage::PostUpdate, |s| {
            s.add_nested_stage(
                SystemStage::new("debug")
                    .with_should_run(|debug: Option<Res<UiDebug>>| {
                        debug.map(|d| d.enable).unwrap_or(false)
                    })
                    .with_system(draw_bounding_boxes),
            )
            .add_system(update_ids)
            .add_system(shaping_gc_system)
            .add_system(update_ui_inputs.after(update_ids))
            .add_system(gc_memory);
        });
    }
}

fn fnv_1a(value: &[u8]) -> u32 {
    fnv_1a_hash(&value)
}

fn fnv_1a_hash(value: &impl Hash) -> u32 {
    let mut hasher = Fnv1a::default();
    value.hash(&mut hasher);
    hasher.0
}

struct Fnv1a(u32);

impl Default for Fnv1a {
    fn default() -> Self {
        Self(0x811c9dc5)
    }
}

impl std::hash::Hasher for Fnv1a {
    fn finish(&self) -> u64 {
        self.0 as u64
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= *byte as u32;
            self.0 = self.0.wrapping_mul(0x1000193);
        }
    }
}

#[derive(Clone)]
pub struct ShapeKey {
    pub text: String,
    pub size: u32,
    pub font: WeakHandle<OwnedTypeFace>,
    // TODO: include font handle, shaping info etc
}

impl Eq for ShapeKey {}

impl PartialEq for ShapeKey {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text && self.size == other.size && self.font.id() == other.font.id()
    }
}

impl std::hash::Hash for ShapeKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        self.size.hash(state);
        self.font.id().hash(state);
    }
}

#[derive(Default)]
pub struct TextTextureCache(pub HashMap<ShapeKey, assets::Handle<ShapingResult>>);

#[derive(Debug)]
pub struct ShapingResult {
    pub glyphs: harfrust::Buffer,
    pub texture: TextDrawResponse,
    last_access: u64,
}

/// assign new ids, lhs = rhs
fn update_ids(
    mut lhs: ResMut<UiIds>,
    mut rhs: ResMut<NextUiIds>,
    mut inputs: ResMut<NextUiInputs>,
) {
    let ids = &mut rhs.0;
    ids.sort_by_key(|x| x.layer);
    lhs.clear();
    for idset in ids.drain(..) {
        if idset.has_added_flag(InteractionFlag::Hovered) {
            lhs.hovered.insert(idset.id);
            lhs.top_hovered = idset.id;
            lhs.top_hovered_layer = idset.layer;
        }
        if idset.has_added_flag(InteractionFlag::Active) {
            lhs.active = idset.id;
        }
        if idset.has_added_flag(InteractionFlag::Scrolling) {
            lhs.scrolling = idset.id;
        }
        if idset.has_added_flag(InteractionFlag::Dragged) {
            lhs.active = idset.id;
            lhs.dragged = idset.id;
        }
        if idset.has_added_flag(InteractionFlag::ContextMenu) {
            lhs.context_menu = idset.id;
        }
    }
    if !lhs.hovered.is_empty() || lhs.scrolling != UiId::SENTINEL || lhs.dragged != UiId::SENTINEL {
        inputs.wants_mouse = true;
    }
}

#[derive(Default, Debug, Clone)]
pub struct UiIds {
    hovered: HashSet<UiId>,
    /// Topmost hovered widget
    top_hovered: UiId,
    /// Layer of the topmost hovered widget
    top_hovered_layer: u16,
    active: UiId,
    dragged: UiId,
    context_menu: UiId,
    scrolling: UiId,
}

impl UiIds {
    pub fn clear(&mut self) {
        self.hovered.clear();
        self.top_hovered = UiId::SENTINEL;
        self.top_hovered_layer = 0;
        self.active = UiId::SENTINEL;
        self.dragged = UiId::SENTINEL;
        self.context_menu = UiId::SENTINEL;
        self.scrolling = UiId::SENTINEL;
    }
}
pub struct NextUiIds(pub Vec<NextUiIdSet>);

impl NextUiIds {
    pub fn push(&mut self, id: UiId, layer: u16) -> &mut NextUiIdSet {
        if self.0.last_mut().map(|x| x.id != id).unwrap_or(true) {
            self.0.push(NextUiIdSet {
                layer,
                id,
                added_flags: 0,
            });
        }
        self.0.last_mut().unwrap()
    }
}

// bit flags
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InteractionFlag {
    Hovered = 1,
    Active = 2,
    Dragged = 4,
    ContextMenu = 8,
    Scrolling = 16,
}

impl InteractionFlag {
    fn write_interaction_flags(f: &mut std::fmt::Formatter<'_>, flags: u8) -> std::fmt::Result {
        write!(f, "[ ")?;
        let mut has = false;
        if (flags & (Self::Hovered as u8)) != 0 {
            write!(f, "Hovered")?;
            has = true;
        }
        if (flags & (Self::Active as u8)) != 0 {
            if has {
                write!(f, " ")?;
            }
            write!(f, "Active")?;
            has = true;
        }
        if (flags & (Self::Dragged as u8)) != 0 {
            if has {
                write!(f, " ")?;
            }
            write!(f, "Dragged")?;
            has = true;
        }
        if (flags & (Self::ContextMenu as u8)) != 0 {
            if has {
                write!(f, " ")?;
            }
            write!(f, "ContextMenu")?;
        }
        if (flags & (Self::Scrolling as u8)) != 0 {
            if has {
                write!(f, " ")?;
            }
            write!(f, "Scrolling")?;
        }
        write!(f, " ]")
    }
}

#[derive(Default, Clone, Copy)]
pub struct NextUiIdSet {
    pub id: UiId,
    pub layer: u16,
    pub added_flags: u8,
}

impl std::fmt::Debug for NextUiIdSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NextUiIdSet")
            .field("id", &self.id)
            .field("layer", &self.layer)
            .field_with("added_flags", |f| {
                InteractionFlag::write_interaction_flags(f, self.added_flags)
            })
            .finish()
    }
}

impl NextUiIdSet {
    pub fn add_flag(&mut self, flag: InteractionFlag) {
        self.added_flags |= flag as u8;
    }

    pub fn remove_flag(&mut self, flag: InteractionFlag) {
        self.added_flags &= !(flag as u8);
    }

    pub fn has_added_flag(&self, flag: InteractionFlag) -> bool {
        (self.added_flags & flag as u8) != 0
    }
}

#[derive(Default)]
struct NextBoundingBoxes(HashMap<UiId, UiRect>);

impl NextBoundingBoxes {
    pub fn insert(&mut self, k: UiId, v: UiRect) {
        self.0.insert(k, v);
    }

    pub fn remove(&mut self, k: &UiId) {
        self.0.remove(k);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// UI context object. Use this to builder your user interface
pub struct UiState {
    /// Stack of parents in the UI tree
    id_stack: Vec<IdxType>,
    widget_ids: Vec<UiId>,
    widget_properties: Vec<WidgetProperties>,

    color_rects: Vec<DrawColorRect>,
    texture_rects: Vec<DrawTextureRect>,
    text_rects: Vec<DrawTextRect>,
    scissors: Vec<UiRect>,
    scissor_idx: u32,
    bounds: UiRect,
    viewport: UiRect,

    /// Layers go from back to front
    layer: u16,
    /// Highest layer emitted since this was last reset, ignoring layers at or
    /// above `CONTEXT_LAYER`. Used to measure a window's band height.
    max_layer: u16,

    /// used for writing
    next_bounding_boxes: NextBoundingBoxes,
    /// used for reading
    last_bounding_boxes: HashMap<UiId, UiRect>,

    rect_history: Vec<UiRect>,

    /// Hash of the current tree root
    root_hash: u32,
    root_children: u32,

    layout_dir: LayoutDirection,

    windows: HashMap<String, WindowState>,
    window_order: WindowOrder,
    /// First free layer above every window's band, for windows created
    /// mid-frame.
    next_window_base: u16,
    fallback_font: OwnedTypeFace,

    window_allocator: WindowAllocator,
}

#[derive(Debug, Clone, Default)]
pub struct UiInputs {
    wants_keyboard: bool,
    /// keys consumed by the UI
    pub keys: HashSet<KeyCode>,
    wants_mouse: bool,
}

#[derive(Debug, Clone, Default)]
struct NextUiInputs(pub UiInputs);

impl Deref for NextUiInputs {
    type Target = UiInputs;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for NextUiInputs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl UiInputs {
    pub fn clear(&mut self) {
        self.wants_keyboard = false;
        self.keys.clear();
        self.wants_mouse = false;
    }

    pub fn wants_input(&self) -> bool {
        self.wants_keyboard() || self.wants_mouse()
    }

    pub fn wants_keyboard(&self) -> bool {
        self.wants_keyboard || !self.keys.is_empty()
    }

    pub fn wants_mouse(&self) -> bool {
        self.wants_mouse
    }
}

#[derive(Clone)]
pub enum ThemeEntry {
    Color(Color),
    Image(Handle<DynamicImage>),
}

impl From<Color> for ThemeEntry {
    fn from(value: Color) -> Self {
        Self::Color(value)
    }
}

impl From<u32> for ThemeEntry {
    fn from(value: u32) -> Self {
        Self::Color(Color::from_rgba(value))
    }
}

impl From<Handle<DynamicImage>> for ThemeEntry {
    fn from(value: Handle<DynamicImage>) -> Self {
        Self::Image(value)
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme {
            window_background: 0x0395d5ff.into(),
            window_outline_color: 0x0395d5ff.into(),
            window_title_color: 0xcdd6f4ff.into(),
            background: 0x04a5e5ff.into(),
            context_background: 0x02a3e3ff.into(),
            primary_color: 0xcdd6f4ff.into(),
            secondary_color: 0x212224ff.into(),
            button_default: 0x212224ff.into(),
            button_hovered: Some(0x45475aff.into()),
            button_pressed: Some(0x585b70ff.into()),
            button_text_color: None,

            drop_target_default: 0x0.into(),
            drop_target_hovered: Some(0xcdd6f4ff.into()),

            text_padding: 5,
            font_size: 12,
            padding: Padding::splat(5),
            scroll_bar_size: 12,
            window_title_height: 32,
            font: Default::default(),
            window_padding: 4,
            button_width: WrapperSize::Content,
            button_height: WrapperSize::Content,
            grid_row_border_height: 0,
            grid_row_border_color: Color::BLACK,
        }
    }
}

impl UiState {
    pub fn new() -> Self {
        Self {
            id_stack: Default::default(),
            widget_ids: Default::default(),
            widget_properties: Default::default(),
            color_rects: Default::default(),
            text_rects: Default::default(),
            texture_rects: Default::default(),
            scissors: Default::default(),
            scissor_idx: 0,
            bounds: Default::default(),
            viewport: Default::default(),
            layer: 0,
            max_layer: 0,
            next_bounding_boxes: Default::default(),
            last_bounding_boxes: Default::default(),
            rect_history: Default::default(),
            root_hash: 0,
            root_children: 0,
            layout_dir: LayoutDirection::TopDown(HorizontalAlignment::Left),
            windows: Default::default(),
            window_order: Default::default(),
            next_window_base: WINDOW_LAYER,
            fallback_font: text::parse_font(
                include_bytes!("./ui/Roboto-Regular.ttf").as_slice(),
                0,
            )
            .unwrap(),
            window_allocator: WindowAllocator {
                next: IVec2::new(100, 100),
            },
        }
    }

    pub fn window_order(&self) -> &WindowOrder {
        &self.window_order
    }
}

impl Default for UiState {
    fn default() -> Self {
        Self::new()
    }
}

/// Macro to generate Theme and ThemeOverride
macro_rules! theme {
    ($($name: ident : $ty: ty, $with: ident, $from: ident,)*) => {
        #[derive(Clone)]
        pub struct Theme {
            $(pub $name: $ty),*
        }

        #[derive(Default, Clone)]
        pub struct ThemeOverride {
            $(pub $name: Option<$ty>),*
        }

        impl ThemeOverride {
            $(
            pub fn $with(mut self, value: impl Into<Option<$ty>>) -> Self {
                self.$name = value.into();
                self
            }

            pub fn $from(value: impl Into<Option<$ty>>) -> Self {
                Self {
                    $name: value.into(),
                    ..Default::default()
                }
            }
            )*

            /// The returned ThemeOverride will revert the effects of this apply
            pub fn apply(mut self, theme: &mut Theme) -> Self {
                $(
                if let Some(x) = self.$name.take() {
                    self.$name = Some(std::mem::replace(&mut theme.$name, x));
                }
                )*

                self
            }
        }
    };
}

theme!(
    background: ThemeEntry, with_background, from_background,
    window_background: ThemeEntry, with_window_background, from_window_background,
    window_title_color: Color, with_window_title_color, from_window_title_color,
    window_outline_color: Color, with_window_outline_color, from_window_outline_color,
    primary_color: Color, with_primary_color, from_primary_color,
    secondary_color: Color, with_secondary_color, from_secondary_color,
    button_default: ThemeEntry, with_button_default, from_button_default,
    button_hovered: Option<ThemeEntry>, with_button_hovered, from_button_hovered,
    button_pressed: Option<ThemeEntry>, with_button_pressed, from_button_pressed,
    button_text_color: Option<Color>, with_button_text_color, from_button_text_color,
    context_background: ThemeEntry, with_context_background, from_context_background,
    drop_target_default: ThemeEntry, with_drop_target_default, from_drop_target_default,
    drop_target_hovered: Option<ThemeEntry>, with_drop_target_hovered, from_drop_target_hovered,
    text_padding: u16, with_text_padding, from_text_padding,
    font_size: u16, with_font_size, from_font_size,
    padding: Padding, with_padding, from_padding,
    scroll_bar_size: u16, with_scroll_bar_size, from_scroll_bar_size,
    window_title_height: u8, with_window_title_height, from_window_title_height,
    font: Handle<OwnedTypeFace>, with_font, from_font,
    window_padding: u8, with_window_padding, from_window_padding,
    button_width: WrapperSize, with_button_width, from_button_width,
    button_height: WrapperSize, with_button_height, from_button_height,
    grid_row_border_height: i32, with_grid_row_border_height, from_grid_row_border_height,
    grid_row_border_color: Color, with_grid_row_border_color, from_grid_row_border_color,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutDirection {
    Center,
    TopDown(HorizontalAlignment),
    BottomUp(HorizontalAlignment),
    LeftRight(VerticalAlignment),
    RightLeft(VerticalAlignment),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ContainerSize {
    Coord(UiCoord),
    /// Fit to content
    #[default]
    Fit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiCoord {
    Absolute(i32),
    Percent(i8),
}

impl Default for UiCoord {
    fn default() -> Self {
        Self::Absolute(0)
    }
}

impl From<i32> for UiCoord {
    fn from(value: i32) -> Self {
        Self::Absolute(value)
    }
}

impl UiCoord {
    pub fn as_absolute(self, max: i32) -> i32 {
        match self {
            UiCoord::Absolute(x) => x,
            UiCoord::Percent(p) => {
                let p = p as f64 / 100.0;
                (max as f64 * p).round() as i32
            }
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PanelDescriptor {
    pub width: ContainerSize,
    pub height: ContainerSize,
    pub horizonal: HorizontalAlignment,
    pub vertical: VerticalAlignment,
    pub content_layout: Option<LayoutDirection>,
    pub padding: Option<Padding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HorizontalAlignment {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VerticalAlignment {
    #[default]
    Top,
    Center,
    Bottom,
}

fn shaping_gc_system(
    mut texture_cache: ResMut<TextTextureCache>,
    shaping_results: Res<assets::Assets<ShapingResult>>,
    tick: Res<Tick>,
) {
    // maximum number of items to be collected per tick
    // TODO: configure
    let mut max = 100;
    texture_cache.0.retain(|_, k| {
        if max == 0 {
            return true;
        }
        let Some(sh) = shaping_results.get_by_id(k.id()) else {
            max -= 1;
            return false;
        };
        // TODO: configure ticks
        let retain = tick.0.saturating_sub(sh.last_access) <= 120;
        if !retain {
            max -= 1;
        }
        retain
    });
}

impl<'a> Ui<'a> {
    fn window_resize(
        &mut self,
        window_bounds: UiRect,
        desc: &WindowDescriptor,
        base: u16,
        height: u16,
        horizontal: bool,
        vertical: bool,
    ) {
        debug_assert!(horizontal || vertical);
        const SIZE: i32 = 10;
        ///////////////////////
        // Resize box
        let drag_bounds = UiRect {
            min_x: if horizontal {
                window_bounds.max_x - SIZE
            } else {
                window_bounds.min_x
            },
            min_y: if vertical {
                window_bounds.max_y - SIZE
            } else {
                window_bounds.min_y
            },
            max_x: if horizontal {
                window_bounds.max_x
            } else {
                window_bounds.max_x - SIZE
            },
            max_y: if vertical {
                window_bounds.max_y
            } else {
                window_bounds.max_y - SIZE
            },
        };
        let WidgetInfo {
            id: drag_id,
            is_active,
            ..
        } = self.begin_widget();
        let is_hovered = self.contains_mouse(drag_id) && self.is_top_hovered_window(base, height);
        if is_active {
            if self.mouse_down() {
                self.set_active(drag_id);
            }
            let state: &mut WindowState = self.ui_state.windows.get_mut(desc.name).unwrap();

            let drag_start = state.drag_start;

            let mut offset = IVec2::new(
                (self.mouse.cursor_position.x - drag_start.x) as i32,
                (self.mouse.cursor_position.y - drag_start.y) as i32,
            );
            if !horizontal {
                offset.x = 0;
            }
            if !vertical {
                offset.y = 0;
            }

            let drag_anchor = state.drag_anchor;
            state.size = drag_anchor + offset;
        } else {
            if !self.is_anything_active() && is_hovered && self.mouse_down() {
                let state: &mut WindowState = self.ui_state.windows.get_mut(desc.name).unwrap();
                state.drag_start = self.mouse.cursor_position;
                state.drag_anchor = state.size;
                self.set_active(drag_id);
            }
        }
        if is_hovered {
            self.color_rect_from_rect(drag_bounds, self.theme.primary_color, base + 1);
        }
        self.ui_state
            .next_bounding_boxes
            .insert(drag_id, drag_bounds);
        ///////////////////////
    }

    fn window_decorators(
        &mut self,
        window_bounds: UiRect,
        desc: &WindowDescriptor,
        base: u16,
        height: u16,
    ) {
        self.window_resize(window_bounds, desc, base, height, false, true);
        self.window_resize(window_bounds, desc, base, height, true, false);
        self.window_resize(window_bounds, desc, base, height, true, true);
    }

    /// returns the last scissor_idx
    pub fn push_scissor(&mut self, scissor_bounds: UiRect) -> u32 {
        let res = self.ui_state.scissor_idx;
        let current_scissor = self.ui_state.scissors[res as usize];

        self.ui_state.scissor_idx = self.ui_state.scissors.len() as u32;
        match scissor_bounds.intersection(current_scissor) {
            Some(actual_scissor) => {
                self.ui_state.scissors.push(actual_scissor);
            }
            None => {
                // TODO:
                // technically we could leave the scissor_idx alone and not push anything here
                // but that causes a crash which I don't have a cpaacity to debug
                self.ui_state.scissors.push(current_scissor);
            }
        }
        res
    }

    #[inline]
    fn set_hovered(&mut self, id: UiId) {
        self.next_ids
            .push(id, self.ui_state.layer)
            .add_flag(InteractionFlag::Hovered);
    }

    #[inline]
    fn set_context_menu(&mut self, id: UiId) {
        self.next_ids
            .push(id, self.ui_state.layer)
            .add_flag(InteractionFlag::ContextMenu);
    }

    #[inline]
    fn set_scrolling(&mut self, id: UiId) {
        self.next_ids
            .push(id, self.ui_state.layer)
            .add_flag(InteractionFlag::Scrolling);
    }

    #[inline]
    fn set_active(&mut self, id: UiId) {
        self.next_ids
            .push(id, self.ui_state.layer)
            .add_flag(InteractionFlag::Active);
    }

    #[inline]
    pub fn is_anything_dragged(&self) -> bool {
        self.ids.dragged != UiId::SENTINEL
    }

    #[inline]
    pub fn is_dragged(&self, id: UiId) -> bool {
        id != UiId::SENTINEL
    }

    #[inline]
    pub fn is_scrolling(&self, id: UiId) -> bool {
        self.ids.scrolling == id
    }

    #[inline]
    pub fn is_anything_scrolling(&self) -> bool {
        self.ids.scrolling != UiId::SENTINEL
    }

    #[inline]
    pub fn is_context_menu_open(&self) -> bool {
        self.ids.context_menu != UiId::SENTINEL
    }

    pub fn clear_active(&mut self) {
        self.next_ids
            .push(UiId::SENTINEL, self.ui_state.layer)
            .remove_flag(InteractionFlag::Active);
    }

    pub fn current_id(&self) -> UiId {
        self.ui_state
            .id_stack
            .last()
            .copied()
            .and_then(|i| self.ui_state.widget_ids.get(i as usize))
            .copied()
            .unwrap_or_default()
    }

    #[inline]
    pub fn is_active(&self, id: UiId) -> bool {
        self.ids.active == id
    }

    #[inline]
    pub fn is_anything_active(&self) -> bool {
        self.ids.active != UiId::SENTINEL
    }

    #[inline]
    pub fn is_hovered(&self, id: UiId) -> bool {
        self.ids.hovered.contains(&id)
    }

    #[inline]
    pub fn is_top_hovered(&self, id: UiId) -> bool {
        self.ids.top_hovered == id
    }

    /// True when the topmost hovered widget belongs to the window whose band
    /// starts at `base`, so nothing from another window covers this point.
    #[inline]
    fn is_top_hovered_window(&self, base: u16, height: u16) -> bool {
        layer_in_band(self.ids.top_hovered_layer, base, height)
    }

    #[inline]
    pub fn has_context_menu(&self, id: UiId) -> bool {
        self.ids.context_menu == id
    }

    #[inline]
    pub fn mouse_up(&self) -> bool {
        self.mouse.just_released.contains(&MouseButton::Left)
    }

    #[inline]
    pub fn mouse_down(&self) -> bool {
        self.mouse.pressed.contains(&MouseButton::Left)
    }

    #[inline]
    pub fn contains_mouse(&self, id: UiId) -> bool {
        let Some(bbox) = self.widget_bounds(id) else {
            return false;
        };
        let mouse = self.mouse.cursor_position;
        bbox.contains_point(mouse.x as i32, mouse.y as i32)
    }

    pub fn widget_bounds(&self, id: UiId) -> Option<UiRect> {
        let mut bbox = *self.ui_state.last_bounding_boxes.get(&id)?;
        if let Some(scissor) = self
            .ui_state
            .scissors
            .get(self.ui_state.scissor_idx as usize)
        {
            bbox = bbox.intersection(*scissor)?;
        }
        Some(bbox)
    }

    #[inline]
    fn set_not_active(&mut self, id: UiId) {
        if self.ids.active == id {
            self.next_ids
                .push(id, self.ui_state.layer)
                .remove_flag(InteractionFlag::Active);
        }
    }

    pub fn horizontal(
        &mut self,
        vertical_alignment: impl Into<Option<VerticalAlignment>>,
        contents: impl FnOnce(&mut Self),
    ) {
        self._with_layout(
            contents,
            LayoutDirection::LeftRight(vertical_alignment.into().unwrap_or(VerticalAlignment::Top)),
        );
    }

    pub fn horizontal_rev(
        &mut self,
        vertical_alignment: impl Into<Option<VerticalAlignment>>,
        contents: impl FnOnce(&mut Self),
    ) {
        self._with_layout(
            contents,
            LayoutDirection::RightLeft(vertical_alignment.into().unwrap_or(VerticalAlignment::Top)),
        );
    }

    pub fn vertical(
        &mut self,
        horizontal_alignment: impl Into<Option<HorizontalAlignment>>,
        contents: impl FnOnce(&mut Self),
    ) {
        self._with_layout(
            contents,
            LayoutDirection::TopDown(
                horizontal_alignment
                    .into()
                    .unwrap_or(HorizontalAlignment::Left),
            ),
        );
    }

    pub fn vertical_rev(
        &mut self,
        horizontal_alignment: impl Into<Option<HorizontalAlignment>>,
        contents: impl FnOnce(&mut Self),
    ) {
        self._with_layout(
            contents,
            LayoutDirection::BottomUp(
                horizontal_alignment
                    .into()
                    .unwrap_or(HorizontalAlignment::Left),
            ),
        );
    }

    fn _with_layout(&mut self, contents: impl FnOnce(&mut Self), layout: LayoutDirection) {
        let WidgetInfo { id, .. } = self.begin_widget();
        let history_start = self.ui_state.rect_history.len();
        let bounds = self.ui_state.bounds;
        let layout = mem::replace(&mut self.ui_state.layout_dir, layout);
        ///////////////////////
        self.children_content(contents);
        ///////////////////////
        self.ui_state.layout_dir = layout;
        self.ui_state.bounds = bounds;
        self.with_theme_override(
            ThemeOverride::default().with_padding(Padding::splat(0)),
            |ui| {
                ui.submit_rect_group(id, history_start);
            },
        );
    }

    /// If `hide` is true, then the inner contents are not rendered
    /// Useful for keeping the Id stack consistent
    pub fn hidden(&mut self, hide: bool, contents: impl FnOnce(&mut Self)) {
        let _id = self.begin_widget();
        if !hide {
            self.push_child();
            contents(self);
            self.pop_child();
        }
    }

    /// submit a new rect that contains all rects submitted beginning at history_start index
    fn submit_rect_group(&mut self, id: UiId, history_start: usize) -> UiRect {
        if self.ui_state.rect_history.len() <= history_start {
            // no rects have been submitted
            return UiRect::default();
        }

        let mut rect = self.ui_state.rect_history[history_start];
        self.ui_state.rect_history[history_start + 1..]
            .iter()
            .for_each(|r| rect = rect.grow_over(*r));
        self.submit_rect(id, rect, self.theme.padding);
        rect
    }

    pub fn grid<'b>(&mut self, columns: u32, contents: impl FnOnce(&mut Columns) + 'b)
    where
        'a: 'b,
    {
        let WidgetInfo { id, .. } = self.begin_widget();
        let cols = columns as i32;
        let history_start = self.ui_state.rect_history.len();
        let old_bounds = self.padd_bounds();
        let bounds = self.ui_state.bounds;
        let width = bounds.width() / cols + 1;

        let dims = (0..cols)
            .map(|i| [bounds.min_x + i * width, bounds.min_x + (i + 1) * width, 0])
            .collect();

        let mut cols = Columns {
            ctx: self.into(),
            cols: columns,
            dims,
        };
        self.push_child();
        self.begin_widget();
        ///////////////////////
        contents(&mut cols);
        ///////////////////////

        self.submit_widget(id);
        self.pop_child();
        self.ui_state.bounds = old_bounds;
        self.with_theme_override(
            ThemeOverride::default().with_padding(Padding::splat(0)),
            |ui| {
                ui.submit_rect_group(id, history_start);
            },
        );
    }

    pub fn color_rect_from_rect(&mut self, rect: UiRect, color: Color, layer: u16) {
        self.color_rect(
            rect.min_x,
            rect.min_y,
            rect.width(),
            rect.height(),
            color,
            layer,
        );
    }

    pub fn color_rect_from_rect_with_outline(
        &mut self,
        rect: UiRect,
        color: Color,
        layer: u16,
        outline_color: Color,
        outline_radius: u32,
    ) {
        self.color_rect_with_outline(
            rect.min_x,
            rect.min_y,
            rect.width(),
            rect.height(),
            color,
            outline_radius,
            outline_color,
            layer,
        );
    }

    pub fn color_rect(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        color: Color,
        layer: u16,
    ) {
        self.record_layer(layer);
        assert!(!self.ui_state.scissors.is_empty());
        let scissor = self.ui_state.scissor_idx;
        self.ui_state.color_rects.push(DrawColorRect {
            x,
            y,
            w: width,
            h: height,
            color: color.0,
            layer,
            scissor,
            ..Default::default()
        })
    }

    pub fn color_rect_with_outline(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        color: Color,
        outline_radius: u32,
        outline_color: Color,
        layer: u16,
    ) {
        self.record_layer(layer);
        assert!(!self.ui_state.scissors.is_empty());
        let scissor = self.ui_state.scissor_idx;
        self.ui_state.color_rects.push(DrawColorRect {
            x,
            y,
            w: width,
            h: height,
            color: color.0,
            layer,
            scissor,
            outline_color: outline_color.0,
            outline_radius,
        })
    }

    /// low level rendering method
    pub fn image_rect(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        image: Handle<DynamicImage>,
        layer: u16,
    ) {
        self.record_layer(layer);
        assert!(!self.ui_state.scissors.is_empty());
        let scissor = self.ui_state.scissor_idx;
        self.ui_state.texture_rects.push(DrawTextureRect {
            x,
            y,
            w: width,
            h: height,
            image,
            layer,
            scissor,
        });
    }

    pub fn text_rect(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        color: Color,
        layer: u16,
        shaping: Handle<ShapingResult>,
    ) {
        self.record_layer(layer);
        assert!(!self.ui_state.scissors.is_empty());
        let scissor = self.ui_state.scissor_idx;
        self.ui_state.text_rects.push(DrawTextRect {
            x,
            y,
            w: width,
            h: height,
            color: color.0,
            layer,
            shaping,
            scissor,
        })
    }

    pub fn get_current_font(&self) -> &OwnedTypeFace {
        if self.fonts.contains(self.theme.font.id())
            && let Some(f) = self.fonts.get(&self.theme.font)
        {
            f
        } else {
            &self.ui_state.fallback_font
        }
    }

    fn shape_and_draw_line(
        &mut self,
        line: String,
        size: u32,
    ) -> (Handle<ShapingResult>, &mut ShapingResult) {
        let handle = self
            .texture_cache
            .0
            .entry(ShapeKey {
                text: line.clone(),
                size,
                font: self.theme.font.downgrade(),
            })
            .or_insert_with(|| {
                let mut buffer = harfrust::Buffer::new();
                buffer.push_str(&line);
                // harfrust does not infer direction/script/language on its own
                buffer.guess_segment_properties();
                let font = if self.fonts.contains(self.theme.font.id())
                    && let Some(f) = self.fonts.get(&self.theme.font)
                {
                    f
                } else {
                    &self.ui_state.fallback_font
                };

                harfrust::shape(&font.shaper(), &mut buffer, harfrust::ShapeOptions::new())
                    .expect("Failed to shape text");
                assert!(
                    buffer.allocation_successful(),
                    "Text shaping exceeded limits"
                );
                let pic = text::draw_glyph_buffer(&font.face(), &buffer, size).unwrap();

                let shaping = ShapingResult {
                    glyphs: buffer,
                    texture: pic,
                    last_access: 0,
                };

                self.shaping_results.insert(shaping)
            });

        let shape = self.shaping_results.get_mut(handle).unwrap();
        shape.last_access = self.tick.0;
        (handle.clone(), shape)
    }

    pub fn with_theme(&mut self, theme: Theme, contents: impl FnOnce(&mut Self)) {
        let t = mem::replace(&mut *self.theme, theme);

        ///////////////////////
        contents(self);
        ///////////////////////

        *self.theme = t;
    }

    pub fn with_theme_override(&mut self, theme: ThemeOverride, contents: impl FnOnce(&mut Self)) {
        let theme = theme.apply(&mut self.theme);

        ///////////////////////
        contents(self);
        ///////////////////////

        theme.apply(&mut self.theme);
    }

    pub fn image(
        &mut self,
        image: Handle<DynamicImage>,
        width: UiCoord,
        height: UiCoord,
    ) -> Response<()> {
        let WidgetInfo {
            id,
            is_hovered,
            is_active,
            ..
        } = self.begin_widget();
        let layer = self.ui_state.layer;

        let width = width.as_absolute(self.ui_state.bounds.width());
        let height = height.as_absolute(self.ui_state.bounds.height());

        let rect = layout_rect(RectLayoutDescriptor {
            width,
            height,
            padding: Some(self.theme.padding),
            dir: self.ui_state.layout_dir,
            bounds: self.ui_state.bounds,
        });

        self.image_rect(rect.min_x, rect.min_y, width, height, image, layer);
        self.submit_rect(id, rect, self.theme.padding);

        Response {
            id,
            hovered: is_hovered,
            active: is_active,
            inner: (),
            rect,
        }
    }

    pub fn label(&mut self, label: impl Into<String>) -> Response<()> {
        let WidgetInfo {
            id,
            is_hovered,
            is_active,
            ..
        } = self.begin_widget();
        let layer = self.ui_state.layer;
        let label = label.into();

        // shape the text
        // shape it at the origin and translate later, when the full rect is layouted
        let mut w = 0;
        let mut h = 0;
        let mut text_y = 0;
        let mut line_height = 0;
        let text_rects = self.ui_state.text_rects.len();
        for line in label.split('\n') {
            if line.is_empty() {
                text_y += line_height;
                continue;
            }
            let (handle, e) =
                self.shape_and_draw_line(line.to_owned(), self.theme.font_size as u32);
            let pic = &e.texture;
            let line_width = pic.width() as i32;
            line_height = pic.height() as i32;
            w = w.max(line_width);
            h += line_height;

            self.text_rect(
                0,
                text_y,
                line_width,
                line_height,
                self.theme.secondary_color,
                layer + 1,
                handle,
            );
            text_y += line_height;
        }

        let text_padding = self.theme().text_padding as i32;

        let rect = layout_rect(RectLayoutDescriptor {
            padding: Some(self.theme.padding),
            width: w + 2 * text_padding,
            height: h + 2 * text_padding,
            dir: self.ui_state.layout_dir,
            bounds: self.ui_state.bounds,
        });

        self.submit_rect(id, rect, self.theme.padding);

        let offset = inset_rect(rect, Padding::splat(text_padding));

        for r in &mut self.ui_state.text_rects[text_rects..] {
            r.x += offset.min_x;
            r.y += offset.min_y;
        }

        Response {
            id,
            hovered: is_hovered,
            active: is_active,
            inner: (),
            rect,
        }
    }

    /// When a widget has been completed, submit its bounding rectangle
    fn submit_rect(&mut self, id: UiId, rect: UiRect, padding: impl Into<Option<Padding>>) {
        let [p_left, p_right, p_top, p_bot] = padding
            .into()
            .map(|p| p.as_abs(self.ui_state.bounds.width(), self.ui_state.bounds.height()))
            .unwrap_or_default();

        let rect_original = rect;
        let mut rect_inflated = rect;
        rect_inflated.min_x -= p_left;
        rect_inflated.max_x += p_right;
        rect_inflated.min_y -= p_top;
        rect_inflated.max_y += p_bot;

        let dir = self.ui_state.layout_dir;
        advance_layout_bounds(&mut self.ui_state.bounds, dir, rect_inflated);

        // these are considered during interactions, no padding is added
        self.ui_state.next_bounding_boxes.insert(id, rect_original);
        self.ui_state.rect_history.push(rect_original);
    }

    fn begin_widget(&mut self) -> WidgetInfo {
        let (parent, children) = self
            .ui_state
            .id_stack
            .iter()
            .rev()
            .skip(1)
            .find(|i| **i != SENTINEL)
            .map(|i| *i as usize)
            .and_then(|parent_idx| {
                let parent_id = self.ui_state.widget_ids.get(parent_idx).copied()?;
                let ch = &mut self.ui_state.widget_properties[parent_idx].children;
                *ch += 1;

                Some((parent_id, *ch))
            })
            .unwrap_or_else(|| {
                let children = self.ui_state.root_children;
                self.ui_state.root_children += 1;
                (
                    UiId {
                        uid: self.ui_state.root_hash,
                        ..UiId::SENTINEL
                    },
                    children as usize,
                )
            });

        let index = self.ui_state.widget_ids.len() as IdxType;
        let hash = fnv_1a_hash(&(parent.uid, children));
        let id = UiId {
            parent: parent.uid,
            uid: hash,
        };
        self.ui_state.widget_ids.push(id);
        self.ui_state
            .widget_properties
            .push(WidgetProperties::default());
        debug_assert_eq!(
            self.ui_state.widget_ids.len(),
            self.ui_state.widget_properties.len()
        );
        if let Some(i) = self.ui_state.id_stack.last_mut() {
            *i = index;
        }
        let is_hovered = self.contains_mouse(id);
        if is_hovered {
            self.set_hovered(id);
        }
        WidgetInfo {
            id,
            parent,
            is_hovered,
            is_active: self.is_active(id),
            rect: self.widget_bounds(id).unwrap_or_default(),
        }
    }

    #[expect(unused)]
    fn submit_widget(&mut self, id: UiId) {
        // TODO:
    }

    fn push_child(&mut self) {
        self.ui_state.id_stack.push(SENTINEL);
    }

    fn pop_child(&mut self) {
        self.ui_state.id_stack.pop();
    }

    pub fn button<'b>(&'b mut self, desc: impl Into<ButtonDescriptor<'b>>) -> ButtonResponse {
        fn _button(
            ui: &mut Ui,
            ButtonDescriptor {
                payload,
                width,
                height,
            }: ButtonDescriptor,
        ) -> ButtonResponse {
            let width = width.unwrap_or(ui.theme.button_width);
            let height = height.unwrap_or(ui.theme.button_height);

            let WidgetInfo {
                id,
                is_hovered,
                is_active,
                ..
            } = ui.begin_widget();
            let layer = ui.ui_state.layer;

            let mut pressed = false;
            let mut bg_color = ui.theme.button_default.clone();
            if is_active {
                bg_color = ui
                    .theme
                    .button_pressed
                    .as_ref()
                    .unwrap_or(&ui.theme.button_default)
                    .clone();
                if ui.mouse_up() {
                    if is_hovered {
                        pressed = true;
                    }
                } else {
                    ui.set_active(id);
                }
            } else if ui.is_top_hovered(id) {
                bg_color = ui
                    .theme
                    .button_hovered
                    .as_ref()
                    .unwrap_or(&ui.theme.button_default)
                    .clone();
                if !ui.is_anything_dragged() && ui.mouse_down() {
                    ui.set_active(id);
                }
            }

            let rect = if let Some(label) = payload.as_str() {
                // shape the text
                let mut text_width = 0;
                let mut text_height = 0;
                let mut text_y = 0;
                let text_color = ui.theme.button_text_color.unwrap_or(ui.theme.primary_color);

                let text_rect_idx = ui.ui_state.text_rects.len();

                for line in label.split('\n').filter(|l| !l.is_empty()) {
                    let (handle, e) =
                        ui.shape_and_draw_line(line.to_owned(), ui.theme.font_size as u32);
                    let pic = &e.texture;
                    let line_width = pic.width() as i32;
                    let line_height = pic.height() as i32;
                    text_height += line_height + 1;

                    let mut delta = 0;
                    if !is_active {
                        // add a shadow
                        ui.text_rect(
                            0,
                            text_y + 1,
                            line_width,
                            line_height,
                            Color::BLACK,
                            layer + 1,
                            handle.clone(),
                        );
                    } else {
                        // if active, then move the text into the shadow's position
                        // so it appears to have lowered
                        delta = 1
                    }
                    text_width = text_width.max(line_width + delta);
                    ui.text_rect(
                        delta,
                        text_y + delta,
                        line_width,
                        line_height,
                        text_color,
                        layer + 2,
                        handle,
                    );
                    text_y += line_height;
                }
                // background
                let text_padding = ui.theme().text_padding as i32;

                let width = match width {
                    WrapperSize::Content => text_width + 2 * text_padding,
                    WrapperSize::Size(ui_coord) => ui_coord.as_absolute(ui.ui_state.bounds.width()),
                };
                let height = match height {
                    WrapperSize::Content => text_height + 2 * text_padding,
                    WrapperSize::Size(ui_coord) => {
                        ui_coord.as_absolute(ui.ui_state.bounds.height())
                    }
                };

                let rect = layout_rect(RectLayoutDescriptor {
                    padding: Some(ui.theme.padding),
                    width,
                    height,
                    dir: ui.ui_state.layout_dir,
                    bounds: ui.ui_state.bounds,
                });
                let offset = layout_rect(RectLayoutDescriptor {
                    padding: None,
                    width: text_width,
                    height: text_height,
                    dir: LayoutDirection::Center,
                    bounds: rect,
                });

                for r in &mut ui.ui_state.text_rects[text_rect_idx..] {
                    r.x += offset.min_x;
                    r.y += offset.min_y;
                }
                rect
            } else {
                match payload {
                    ButtonDescriptorPayload::Label(_) | ButtonDescriptorPayload::OwnedLabel(_) => {
                        unreachable!()
                    }
                    ButtonDescriptorPayload::Image(image) => {
                        let width = width
                            .as_size()
                            .map(|s| s.as_absolute(ui.ui_state.bounds.width()))
                            .unwrap_or(100);
                        let height = height
                            .as_size()
                            .map(|s| s.as_absolute(ui.ui_state.bounds.height()))
                            .unwrap_or(100);

                        let padding = 1;
                        let rect = layout_rect(RectLayoutDescriptor {
                            padding: Some(ui.theme.padding),
                            width: width + 2 * padding,
                            height: height + 2 * padding,
                            dir: ui.ui_state.layout_dir,
                            bounds: ui.ui_state.bounds,
                        });
                        let inner = inset_rect(rect, Padding::splat(padding));

                        let last_layer = ui.push_layer();

                        ui.image_rect(
                            inner.min_x,
                            inner.min_y,
                            inner.width(),
                            inner.height(),
                            image,
                            ui.ui_state.layer,
                        );

                        ui.ui_state.layer = last_layer;

                        rect
                    }
                }
            };
            ui.color_rect_from_rect_with_outline(
                rect,
                Color::TRANSPARENT_BLACK,
                layer,
                Color::BLACK,
                1,
            );
            ui.theme_rect(
                rect.min_x,
                rect.min_y,
                rect.width(),
                rect.height(),
                layer,
                bg_color,
            );
            ui.submit_rect(id, rect, ui.theme.padding);

            ButtonResponse {
                id,
                hovered: is_hovered,
                active: is_active,
                inner: ButtonState { pressed },
                rect,
            }
        }

        _button(self, desc.into())
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn theme_mut(&mut self) -> &mut ResMut<'a, Theme> {
        &mut self.theme
    }

    pub fn get_memory_or_default<'b, T: Default + 'static>(&mut self, id: UiId) -> &'b RefCell<T> {
        self.get_memory_or_insert(id, Default::default)
    }

    pub fn get_memory_or_insert<'c, T: 'static>(
        &mut self,
        id: UiId,
        f: impl FnOnce() -> T,
    ) -> &'c RefCell<T> {
        let key = self.memory_key::<T>(id);
        let res = self
            .memory
            .0
            .entry(key)
            .or_insert_with(|| ErasedMemoryEntry::new(f()));
        unsafe { res.as_inner_ptr::<T>().as_ref() }
    }

    pub fn get_memory<'b, T: 'static>(&self, id: UiId) -> Option<&'b RefCell<T>> {
        let key = self.memory_key::<T>(id);
        self.memory
            .0
            .get(&key)
            .map(|res| unsafe { res.as_inner_ptr::<T>() })
            .map(|ptr| unsafe { ptr.as_ref() })
    }

    pub fn insert_memory<T: 'static>(&mut self, id: UiId, item: T) {
        let key = self.memory_key::<T>(id);
        self.memory.0.insert(key, ErasedMemoryEntry::new(item));
    }

    pub fn remove_memory<T: 'static>(&mut self, id: UiId) -> Option<T> {
        let key = self.memory_key::<T>(id);
        self.memory
            .0
            .remove(&key)
            .map(|res| unsafe { res.into_inner::<T>().into_inner() })
    }

    fn memory_key<T: 'static>(&self, id: UiId) -> (UiId, TypeId) {
        (id, TypeId::of::<T>())
    }

    fn vertical_scroll_bar(
        &mut self,
        scissor_bounds: &UiRect,
        scroll_bar_width: i32,
        layer: u16,
        parent_state: &mut ScrollState,
    ) {
        let WidgetInfo {
            id,
            is_active,
            is_hovered,
            ..
        } = self.begin_widget();

        // bar
        let bounds = UiRect {
            min_x: scissor_bounds.max_x + 1,
            min_y: scissor_bounds.min_y,
            max_x: scissor_bounds.max_x + scroll_bar_width + 1,
            max_y: scissor_bounds.max_y,
        };
        self.color_rect_from_rect_with_outline(
            bounds,
            self.theme.primary_color,
            layer,
            self.theme.secondary_color,
            1,
        );
        self.ui_state.next_bounding_boxes.insert(id, bounds);

        // pip
        let t = parent_state.ty;
        let id = self.current_id();
        let mut y =
            scissor_bounds.min_y + ((scissor_bounds.height() - scroll_bar_width) as f32 * t) as i32;
        if is_active {
            self.set_active(id);
            if self.mouse_up() {
                self.set_not_active(id);
            } else {
                let coord = self.mouse.cursor_position.y as i32;
                let coord = coord.clamp(
                    scissor_bounds.min_y,
                    scissor_bounds.max_y - scroll_bar_width,
                );
                y = coord;
                parent_state.ty = (y - scissor_bounds.min_y) as f32
                    / (scissor_bounds.height() - scroll_bar_width) as f32;
            }
        } else if self.is_top_hovered(id) && is_hovered && self.mouse_down() {
            self.set_active(id);
        }
        let control_box = UiRect {
            min_y: y,
            max_y: y + scroll_bar_width,
            ..bounds
        };
        self.color_rect_from_rect(control_box, self.theme.secondary_color, layer + 1);
        self.ui_state.next_bounding_boxes.insert(id, control_box);
    }

    fn horizontal_scroll_bar(
        &mut self,
        scissor_bounds: &UiRect,
        scroll_bar_height: i32,
        layer: u16,
        parent_state: &mut ScrollState,
    ) {
        let WidgetInfo {
            id,
            is_active,
            is_hovered,
            ..
        } = self.begin_widget();

        // bar
        let bounds = UiRect {
            min_x: scissor_bounds.min_x,
            min_y: scissor_bounds.max_y + 1,
            max_x: scissor_bounds.max_x,
            max_y: scissor_bounds.max_y + 1 + scroll_bar_height,
        };
        self.color_rect_from_rect_with_outline(
            bounds,
            self.theme.primary_color,
            layer,
            self.theme.secondary_color,
            1,
        );
        self.ui_state.next_bounding_boxes.insert(id, bounds);

        // pip
        let t = parent_state.tx;
        let id = self.current_id();
        let mut x =
            scissor_bounds.min_x + ((scissor_bounds.width() - scroll_bar_height) as f32 * t) as i32;
        if is_active {
            self.set_active(id);
            if self.mouse_up() {
                self.set_not_active(id);
            } else {
                let coord = self.mouse.cursor_position.x as i32;
                let coord = coord.clamp(
                    scissor_bounds.min_x,
                    scissor_bounds.max_x - scroll_bar_height,
                );
                x = coord;
                parent_state.tx = (x - scissor_bounds.min_x) as f32
                    / (scissor_bounds.width() - scroll_bar_height) as f32;
            }
        } else if self.is_top_hovered(id) && is_hovered && self.mouse_down() {
            self.set_active(id);
        }
        let control_box = UiRect {
            min_x: x,
            max_x: x + scroll_bar_height,
            ..bounds
        };
        self.color_rect_from_rect(control_box, self.theme.secondary_color, layer + 1);
        self.ui_state.next_bounding_boxes.insert(id, control_box);
    }

    pub fn scroll_area(&mut self, desc: ScrollDescriptor, contents: impl FnOnce(&mut Self)) {
        let scroll_bar_size = self.theme.scroll_bar_size as i32;
        let WidgetInfo { id, is_hovered, .. } = self.begin_widget();
        let width = desc
            .width
            .unwrap_or(UiCoord::Percent(100))
            .as_absolute(self.ui_state.bounds.width());
        let height = desc
            .height
            .unwrap_or(UiCoord::Percent(100))
            .as_absolute(self.ui_state.bounds.height());

        let mut state = self.get_memory_or_default::<ScrollState>(id).borrow_mut();

        let line_height = self.theme.font_size + self.theme.text_padding;

        self.update_scroll_state(desc, id, is_hovered, &mut state, line_height);

        // reset the tick to 0 if the content does not need scrolling (w/h == 0)
        let offset_x = state.tx * state.scroll_width as f32;
        if offset_x == 0.0 {
            state.tx = 0.0;
        }
        let offset_y = state.ty * state.scroll_height as f32;
        if offset_y == 0.0 {
            state.ty = 0.0;
        }

        let old_bounds = self.ui_state.bounds;

        let scissor_bounds = layout_rect(RectLayoutDescriptor {
            width: width - scroll_bar_size,
            height: height - scroll_bar_size,
            padding: None,
            dir: LayoutDirection::LeftRight(VerticalAlignment::Top),
            bounds: old_bounds,
        });

        let mut bounds = layout_rect(RectLayoutDescriptor {
            width,
            height,
            padding: None,
            dir: LayoutDirection::LeftRight(VerticalAlignment::Top),
            bounds: old_bounds,
        });
        let area_bounds = bounds;
        bounds.offset_x(-offset_x as i32);
        bounds.offset_y(-offset_y as i32);

        // Grids and percentage sizes need finite bounds, even when scrolling.
        self.ui_state.bounds = bounds;
        let scissor_idx = self.push_scissor(scissor_bounds);

        let layer = self.push_layer();
        let history_start = self.ui_state.rect_history.len();
        ///////////////////////
        self.children_content(contents);
        ///////////////////////
        let children_bounds = self.history_bounding_rect(history_start);
        self.ui_state
            .rect_history
            .resize_with(history_start, || unreachable!());
        self.ui_state.layer = layer;
        self.ui_state.scissor_idx = scissor_idx;

        let p_horizontal = self.theme.padding.horizonal(area_bounds.width());
        let p_vertical = self.theme.padding.vertical(area_bounds.height());

        // compute the area of the scroll. Area = content bounds - viewport, so only the overlap is
        // counted
        let content_width = children_bounds.max_x + offset_x as i32 - area_bounds.min_x;
        let content_height = children_bounds.max_y + offset_y as i32 - area_bounds.min_y;
        state.scroll_width = (content_width - width + p_horizontal + scroll_bar_size).max(0);
        state.scroll_height = (content_height - height + p_vertical + scroll_bar_size).max(0);

        if desc.width.is_some() && content_width > width {
            let mut scissor_bounds = scissor_bounds;
            if desc.height.is_some() {
                // prevent overlap
                scissor_bounds.max_x -= scroll_bar_size;
            }
            self.horizontal_scroll_bar(&scissor_bounds, scroll_bar_size, layer, &mut state);
        }
        if desc.height.is_some() && content_height > height {
            self.vertical_scroll_bar(&scissor_bounds, scroll_bar_size, layer, &mut state);
        }
        self.ui_state.bounds = old_bounds;
        self.submit_rect(id, area_bounds, self.theme.padding);
    }

    fn update_scroll_state(
        &mut self,
        desc: ScrollDescriptor,
        id: UiId,
        is_hovered: bool,
        state: &mut ScrollState,
        line_height: u16,
    ) {
        if is_hovered {
            self.set_scrolling(id);
        }
        if self.is_scrolling(id) {
            let mut dt = 0.0;
            for ds in self.mouse.scroll.iter() {
                // TODO: insert mouse events into ui_inputs
                match ds {
                    MouseScrollDelta::LineDelta(_, dy) => {
                        dt -= *dy / line_height as f32;
                    }
                    MouseScrollDelta::PixelDelta(physical_position) => {
                        dt -= physical_position.y as f32;
                    }
                }
            }
            if dt != 0.0 {
                let t = if self.keyboard.modifiers.shift {
                    self.ui_inputs.keys.insert(KeyCode::ShiftLeft);
                    self.ui_inputs.keys.insert(KeyCode::ShiftRight);

                    if desc.width.is_none() {
                        return;
                    }
                    &mut state.tx
                } else {
                    if desc.height.is_none() {
                        return;
                    }
                    &mut state.ty
                };
                *t += dt;
                // TODO: animation at edge?
                *t = t.clamp(0.0, 1.0);
            }
        }
    }

    fn history_bounding_rect(&self, history_start: usize) -> UiRect {
        bounding_rect(&self.ui_state.rect_history[history_start..])
    }

    pub fn empty(&mut self, width: i32, height: i32) -> Response<()> {
        let mut bounds = self.ui_state.bounds;
        bounds.resize_w(width);
        bounds.resize_h(height);
        // TODO: layout

        let WidgetInfo {
            id,
            is_hovered,
            is_active,
            ..
        } = self.begin_widget();
        self.submit_rect(id, bounds, self.theme.padding);
        Response {
            id,
            hovered: is_hovered,
            active: is_active,
            rect: bounds,
            inner: (),
        }
    }

    pub fn drag_source(&mut self, contents: impl FnOnce(&mut Self, &DragState)) -> DragResponse {
        let WidgetInfo {
            id,
            is_hovered,
            is_active,
            ..
        } = self.begin_widget();
        let old_bounds = self.padd_bounds();

        let mut state = self.get_memory_or_default::<DragState>(id).borrow_mut();
        let mut is_being_dragged = false;
        if is_active {
            // mark as dragged even if it was just released,
            // otherwise the parent bounds will end
            // up weird for 1 frame
            is_being_dragged = true;
            if self.mouse_down() {
                self.set_active(id);
                let drag_anchor = state.drag_anchor();
                let drag_start = state.drag_start;

                let PhysicalPosition { x: cx, y: cy } = self.mouse.cursor_position;
                let offset = IVec2::new((cx - drag_start.x) as i32, (cy - drag_start.y) as i32);

                // snap the widget to its original location if the cursor has not moved
                state.dragged = offset.length_squared() > 5;
                if state.dragged {
                    state.pos = drag_anchor + offset;
                    self.next_ids
                        .push(id, DRAG_LAYER)
                        .add_flag(InteractionFlag::Dragged);
                }
            } else {
                state.dragged = false;
            }
        } else {
            state.pos = IVec2::new(old_bounds.min_x, old_bounds.min_y);
            if is_hovered && !self.is_anything_active() && self.mouse_down() {
                state.drag_start = self.mouse.cursor_position;
                self.set_active(id);
            }
        }

        let history = mem::take(&mut self.ui_state.rect_history);
        self.ui_state.bounds = layout_rect(RectLayoutDescriptor {
            width: state.content_rect.width(),
            height: state.content_rect.height(),
            padding: None,
            dir: self.ui_state.layout_dir,
            bounds: self.ui_state.bounds,
        });
        self.ui_state.bounds.move_to_x(state.pos.x);
        self.ui_state.bounds.move_to_y(state.pos.y);
        let last_scissor = self.ui_state.scissor_idx;
        let layer = self.ui_state.layer;
        if is_being_dragged {
            // when dragging, the widget may move out of its original scissor
            // since the widget is rendered on top of everything else, just use full-screen scissor
            self.ui_state.scissor_idx = 0;
            self.ui_state.layer = DRAG_LAYER;
        }
        self.ui_state.layer += 1;
        ///////////////////////
        self.children_content(|ui| {
            contents(ui, &state);
        });
        ///////////////////////
        self.ui_state.layer = layer;
        self.ui_state.bounds = old_bounds;
        let child_history = mem::replace(&mut self.ui_state.rect_history, history);
        let mut content_bounds = bounding_rect(&child_history);

        if is_active {
            self.color_rect_from_rect(content_bounds, self.theme.primary_color, layer);
            // move the content_bounds back to their origin, so they're submitted in their original
            // position, so the layout stays the same while dragging
            content_bounds = state.content_rect;
        } else {
            state.content_rect = content_bounds;
            state.pos = state.drag_anchor();
        }
        self.ui_state.scissor_idx = last_scissor;

        self.submit_rect(id, content_bounds, self.theme.padding);

        DragResponse {
            is_being_dragged,
            inner: Response {
                id,
                hovered: is_hovered,
                active: is_being_dragged,
                rect: content_bounds,
                inner: (),
            },
        }
    }

    /// Track the highest layer used, so a window can measure how tall its band
    /// needs to be.
    ///
    /// Context menus, tooltips and dragged widgets draw at or above
    /// `CONTEXT_LAYER` on purpose, above every window. Counting those would
    /// inflate the band of whichever window happened to open them.
    #[inline]
    fn record_layer(&mut self, layer: u16) {
        if layer < CONTEXT_LAYER {
            self.ui_state.max_layer = self.ui_state.max_layer.max(layer);
        }
    }

    /// return the previous layer
    fn push_layer(&mut self) -> u16 {
        let l = self.ui_state.layer;
        self.ui_state.layer = self.ui_state.layer.saturating_add(1);
        self.record_layer(self.ui_state.layer);
        l
    }

    pub fn on_next_layer(&mut self, contents: impl FnOnce(&mut Self)) {
        let l = self.push_layer();
        contents(self);
        self.ui_state.layer = l;
    }

    pub fn drop_target(&mut self, contents: impl FnOnce(&mut Self, DropState)) -> DropResponse {
        let WidgetInfo { id, is_hovered, .. } = self.begin_widget();
        let old_bounds = self.ui_state.bounds;
        let bg_layer = self.push_layer();
        let mut state = DropState {
            id,
            dragged: self.ids.dragged,
            dropped: false,
            hovered: false, // only set if something is being dragged
        };

        if self.is_anything_dragged() {
            state.hovered = is_hovered;
            if is_hovered && self.mouse_up() {
                self.set_active(id);
                state.dropped = true;
            }
        }

        let history_start = self.ui_state.rect_history.len();
        ///////////////////////
        self.children_content(|ui| {
            contents(ui, state);
        });
        ///////////////////////
        self.ui_state.bounds = old_bounds;

        let content_bounds = self.history_bounding_rect(history_start);
        self.submit_rect(id, content_bounds, self.theme.padding);

        let background = if state.hovered {
            self.theme.drop_target_hovered.as_ref()
        } else {
            Some(&self.theme.drop_target_default)
        };
        self.theme_rect(
            content_bounds.min_x,
            content_bounds.min_y,
            content_bounds.width(),
            content_bounds.height(),
            bg_layer,
            background
                .unwrap_or(&self.theme.drop_target_default)
                .clone(),
        );
        self.ui_state.layer = bg_layer;

        DropResponse {
            dropped: state.dropped,
            inner: Response {
                id,
                hovered: is_hovered,
                active: state.dropped,
                rect: content_bounds,
                inner: (),
            },
        }
    }

    /// Mark the given widget as active the first time it appears when no other widget is active
    pub fn wants_focus(&mut self, id: UiId) {
        let WidgetInfo { id: this, .. } = self.begin_widget();

        if !self.is_anything_active() {
            let mut state = self
                .get_memory_or_insert::<WantsFocusState>(this, WantsFocusState::default)
                .borrow_mut();
            if !state.consumed {
                state.consumed = true;
                self.set_active(id);
            }
        }
    }

    pub fn input_string(&mut self, content: &mut String) -> Response<InputResponse> {
        self.input_string_impl(InputStringDescriptor {
            content,
            password: false,
            multiline: false,
        })
    }

    pub fn input_password(&mut self, content: &mut String) -> Response<InputResponse> {
        self.input_string_impl(InputStringDescriptor {
            content,
            password: true,
            multiline: false,
        })
    }

    fn input_string_impl(&mut self, desc: InputStringDescriptor) -> Response<InputResponse> {
        let WidgetInfo {
            id,
            is_hovered,
            mut is_active,
            ..
        } = self.begin_widget();
        let last_layer = self.push_layer();
        let layer = self.ui_state.layer;

        let mut state = self
            .get_memory_or_insert::<TextInputState>(id, || TextInputState {
                cursor: desc.content.len(),
                ..Default::default()
            })
            .borrow_mut();

        let mut changed = false;

        state.cursor = state.cursor.min(desc.content.len());
        let mouse_pos = self.mouse.cursor_position;

        // handle input
        if is_active {
            self.ui_inputs.wants_keyboard = true;
            state.caret_timer.update(self.delta_time.0);
            state.cursor_debounce.update(self.delta_time.0);
            if state.cursor_debounce.just_finished() {
                state.can_move = true;
            }
            if state.caret_timer.just_finished() {
                state.show_caret = !state.show_caret;
            }
            macro_rules! cursor_update {
                ($inner: tt) => {
                    if state.can_move {
                        $inner
                        state.can_move = false;
                        state.cursor_debounce.reset();
                    }
                };
            }

            for k in self.keyboard.pressed.iter() {
                match k {
                    KeyCode::ArrowLeft => {
                        self.ui_inputs.keys.insert(KeyCode::ArrowLeft);
                        cursor_update!({
                            if self.keyboard.pressed.contains(&KeyCode::ControlLeft)
                                || self.keyboard.pressed.contains(&KeyCode::ControlRight)
                            {
                                self.ui_inputs.keys.insert(KeyCode::ControlLeft);
                                self.ui_inputs.keys.insert(KeyCode::ControlRight);
                                state.cursor = 0;
                            } else {
                                state.cursor = state.cursor.saturating_sub(1);
                            }
                        });
                    }
                    KeyCode::ArrowRight => {
                        self.ui_inputs.keys.insert(KeyCode::ArrowRight);
                        cursor_update!({
                            if self.keyboard.pressed.contains(&KeyCode::ControlLeft)
                                || self.keyboard.pressed.contains(&KeyCode::ControlRight)
                            {
                                self.ui_inputs.keys.insert(KeyCode::ControlLeft);
                                self.ui_inputs.keys.insert(KeyCode::ControlRight);
                                state.cursor = desc.content.len();
                            } else {
                                state.cursor = desc.content.len().min(state.cursor + 1);
                            }
                        });
                    }
                    KeyCode::Home => {
                        self.ui_inputs.keys.insert(KeyCode::Home);
                        cursor_update!({
                            state.cursor = 0;
                        });
                    }
                    KeyCode::End => {
                        self.ui_inputs.keys.insert(KeyCode::End);
                        cursor_update!({
                            state.cursor = desc.content.len();
                        });
                    }
                    KeyCode::Backspace => {
                        self.ui_inputs.keys.insert(KeyCode::Backspace);
                        cursor_update!({
                            if state.cursor > 0 {
                                state.cursor -= 1;
                                desc.content.remove(state.cursor);
                                changed = true;
                            }
                        });
                    }
                    KeyCode::Delete => {
                        self.ui_inputs.keys.insert(KeyCode::Delete);
                        cursor_update!({
                            if state.cursor < desc.content.len() {
                                desc.content.remove(state.cursor);
                                changed = true;
                            }
                        });
                    }
                    KeyCode::Enter if desc.multiline => {
                        self.ui_inputs.keys.insert(*k);
                        desc.content.insert(state.cursor, '\n');
                        changed = true;
                        state.cursor += 1;
                    }
                    // for single-line inputs use tab as a means to jump to the next input
                    KeyCode::Tab if desc.multiline => {
                        self.ui_inputs.keys.insert(*k);
                        desc.content.insert(state.cursor, '\t');
                        changed = true;
                        state.cursor += 1;
                    }
                    KeyCode::Tab | KeyCode::Enter | KeyCode::Escape => {
                        self.ui_inputs.keys.insert(*k);
                        // if not multiline, then enter is a noop
                        is_active = false;
                    }
                    // TODO: ctrl + a, selecting with shift
                    _ => 'handler: {
                        self.ui_inputs.keys.insert(*k);
                        if self.keyboard.modifiers.ctrl {
                            break 'handler;
                        }

                        if let Some(text) = self
                            .keyboard
                            .events
                            .get(k)
                            .and_then(|ev| ev.logical_key.to_text())
                        {
                            self.ui_inputs.keys.insert(*k);
                            desc.content.insert_str(state.cursor, text);
                            changed = true;
                            state.cursor += text.len();
                        }
                    }
                }
            }
            if self.keyboard.modifiers.ctrl {
                self.ui_inputs.keys.insert(KeyCode::ControlLeft);
                self.ui_inputs.keys.insert(KeyCode::ControlRight);
                for k in self.keyboard.just_released.iter() {
                    if let KeyCode::KeyC = k {
                        // TODO: copy
                    }
                    if let KeyCode::KeyV = k {
                        // paste text
                        if let Some(ctx) = self.clipboard.as_deref()
                            && let Ok(text) = ctx.get_text()
                        {
                            self.ui_inputs.keys.insert(*k);
                            desc.content.insert_str(state.cursor, text.as_str());
                            changed = true;
                            state.cursor += text.len();
                        }
                    }
                    if let KeyCode::KeyZ = k {
                        // TODO: undo
                    }
                    if let KeyCode::KeyY = k {
                        // TODO: redo
                    }
                }
            }
        } else if self.is_top_hovered(id) && !self.is_anything_dragged() && self.mouse_down() {
            self.set_active(id);
        }

        // shape the text
        let mut w = 0;
        let mut h = 0;
        let x = self.ui_state.bounds.min_x;
        let y = self.ui_state.bounds.min_y;
        let [p_left, p_right, p_top, p_bot] = self
            .theme
            .padding
            .as_abs(self.ui_state.bounds.width(), self.ui_state.bounds.height());
        let text_padding = self.theme.text_padding as i32;
        let [x, y] = [x + p_left + text_padding, y + p_top + text_padding];
        let mut line_width = 0;
        let mut line_height = self.theme.font_size as i32 + 7; // FIXME: +7??
        if !desc.content.is_empty() {
            let mouse_up = self.mouse_up();

            let pl = if !desc.password {
                desc.content.clone()
            } else {
                let width = desc.content.len();
                format!("{:*>width$}", '*')
            };

            let (handle, e) = self.shape_and_draw_line(pl, self.theme.font_size as u32);
            let pic = &e.texture;
            line_width = pic.width() as i32;
            line_height = pic.height() as i32;

            w = w.max(line_width);
            h += line_height;

            if is_active && mouse_up {
                // remap mouse position into 'shape space'
                let mx = mouse_pos.x - x as f64;
                let my = mouse_pos.y - y as f64;
                let width = e.texture.bounds.bounds.width() as f64;
                let height = e.texture.bounds.bounds.width() as f64;

                let sx = width / line_width as f64;
                let sy = height / line_height as f64;

                let mx = mx * sx;
                let my = my * sy;

                for (cluster, glyph_bounds) in e.texture.bounds.glyph_bounds.iter() {
                    // find the cluster where the pointer points to
                    if glyph_bounds.contains_point(mx as i32, my as i32) {
                        state.cursor = *cluster as usize;
                        #[cfg(feature = "tracing")]
                        tracing::debug!("Setting cursor to {}", state.cursor);
                        break;
                    }
                }
            }

            self.text_rect(
                x,
                y,
                line_width,
                line_height,
                self.theme.primary_color,
                layer + 1,
                handle,
            );
        }
        if is_active {
            if state.show_caret {
                // draw caret
                let t = state.cursor as f64 / desc.content.len() as f64;
                let cx = line_width as f64 * t;
                self.color_rect(
                    x + cx as i32,
                    y,
                    1,
                    line_height,
                    self.theme.primary_color,
                    layer + 2,
                );
            }
            if is_hovered || !self.mouse_down() {
                self.set_active(id);
            }
        }

        let w = w.max(self.theme.font_size as i32 * 10);
        let h = h.max(line_height);
        let mut rect = UiRect {
            min_x: x - text_padding,
            min_y: y - text_padding,
            max_x: x + w + text_padding,
            max_y: y + h + text_padding,
        };
        self.color_rect_from_rect(rect, self.theme.secondary_color, layer);
        rect.min_x -= p_left;
        rect.min_y -= p_top;
        rect.max_x += p_right;
        rect.max_y += p_bot;
        self.submit_rect(id, rect, self.theme.padding);
        self.ui_state.layer = last_layer;
        Response {
            hovered: is_hovered,
            active: self.is_active(id),
            inner: InputResponse { changed },
            rect,
            id,
        }
    }

    /// apply padding to the current bounds and return the original
    fn padd_bounds(&mut self) -> UiRect {
        self.padd_bounds_impl(self.theme.padding)
    }

    fn padd_bounds_impl(&mut self, padding: Padding) -> UiRect {
        let bounds = inset_layout_rect(self.ui_state.bounds, padding, self.ui_state.layout_dir);
        std::mem::replace(&mut self.ui_state.bounds, bounds)
    }

    pub fn with_outline(
        &mut self,
        OutlineDescriptor {
            outline_color,
            outline_radius,
        }: OutlineDescriptor,
        content: impl FnOnce(&mut Self),
    ) {
        let WidgetInfo { id, .. } = self.begin_widget();
        let last_layer = self.push_layer();
        let layer = self.push_layer();
        let history_start = self.ui_state.rect_history.len();
        let bounds = self.padd_bounds();

        // Leave one radius for the background inset and one for the stroke.
        let border = 2 * outline_radius as i32;
        self.padd_bounds_impl(Padding::splat(border));
        self.padd_bounds();
        self.children_content(content);

        let mut background = self.history_bounding_rect(history_start);
        background.grow_x(border);
        background.grow_y(border);
        let mut painted = background;
        painted.grow_x(border);
        painted.grow_y(border);

        self.ui_state.bounds = bounds;
        self.submit_rect(id, painted, self.theme.padding);
        self.ui_state.layer = last_layer;
        self.color_rect_from_rect_with_outline(
            background,
            match self.theme().context_background {
                ThemeEntry::Color(color) => color,
                ThemeEntry::Image(_) => self.theme().secondary_color,
            },
            layer,
            outline_color,
            outline_radius,
        );
    }

    fn theme_rect(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        layer: u16,
        entry: ThemeEntry,
    ) {
        match entry {
            ThemeEntry::Color(c) => {
                self.color_rect(x, y, width, height, c, layer);
            }
            ThemeEntry::Image(handle) => {
                self.image_rect(x, y, width, height, handle, layer);
            }
        }
    }

    fn context_menu_from_response<'b>(
        &'b mut self,
        resp: Response<()>,
        context_menu: impl FnOnce(&mut Self, &mut ContextMenuState) + 'b,
    ) -> ContextMenuResponse<'b, 'a> {
        let parent_id = resp.id;
        let contains_mouse = self.contains_mouse(parent_id);

        let id = resp.id;

        let mut state = self
            .get_memory_or_default::<ContextMenuState>(id)
            .borrow_mut();

        let pending_open = state.open;
        state.open = self.has_context_menu(parent_id);
        if state.open {
            let history_start = self.ui_state.rect_history.len();
            let old_layer = mem::replace(&mut self.ui_state.layer, CONTEXT_LAYER + 2);
            let old_bounds = self.ui_state.bounds;
            let old_scissor = mem::replace(&mut self.ui_state.scissor_idx, 0);

            let outline_size = 2;
            let [p_left, p_right, p_top, p_bot] = self
                .theme
                .padding
                .as_abs(self.ui_state.bounds.width(), self.ui_state.bounds.height());
            let p_horizontal = p_left + p_right;
            let p_vertical = p_bot + p_top;

            let margins = [
                p_horizontal + outline_size,
                p_horizontal + outline_size,
                p_vertical + outline_size,
                p_vertical + outline_size,
            ];
            let available = self.ui_state.viewport.size()
                - IVec2::new(margins[0] + margins[1], margins[2] + margins[3]);
            let natural = state.context_size.unwrap_or_default();
            let bar = self.theme.scroll_bar_size as i32;
            let overflow = natural.x > available.x || natural.y > available.y;
            let desired = natural
                + if overflow {
                    IVec2::splat(bar)
                } else {
                    IVec2::ZERO
                };
            let bounds = popup_bounds(state.offset, desired, self.ui_state.viewport, margins);

            let original_bounds = mem::replace(&mut self.ui_state.bounds, bounds);

            let scissor = self.push_scissor(UiRect {
                min_x: bounds.min_x - p_horizontal - outline_size,
                min_y: bounds.min_y - p_vertical - outline_size,
                max_x: bounds.max_x + p_horizontal + outline_size,
                max_y: bounds.max_y + p_vertical + outline_size,
            });

            let mut measured = None;
            ///////////////////////
            self.children_content(|ui| {
                if overflow {
                    ui.scroll_area(
                        ScrollDescriptor {
                            width: Some(UiCoord::Percent(100)),
                            height: Some(UiCoord::Percent(100)),
                        },
                        |ui| {
                            let start = ui.ui_state.rect_history.len();
                            ui.children_content(|ui| context_menu(ui, &mut state));
                            measured = Some(ui.history_bounding_rect(start).size());
                        },
                    );
                } else {
                    context_menu(ui, &mut state);
                }
            });
            ///////////////////////
            self.ui_state.bounds = original_bounds;

            let context_bounds = self.history_bounding_rect(history_start);
            state.context_size = Some(measured.unwrap_or_else(|| context_bounds.size()));

            let mut bounds = context_bounds;
            bounds = bounds.grow_over_point(
                context_bounds.min_x - p_left - outline_size,
                context_bounds.min_y - p_top - outline_size,
            );
            bounds = bounds.grow_over_point(
                context_bounds.max_x + p_right + outline_size,
                context_bounds.max_y + p_bot + outline_size,
            );
            self.submit_rect(id, bounds, self.theme.padding);
            if self.contains_mouse(id) {
                self.next_ids
                    .push(id, CONTEXT_LAYER)
                    .add_flag(InteractionFlag::Hovered);
            }

            self.color_rect(
                bounds.min_x,
                bounds.min_y,
                bounds.width(),
                bounds.height(),
                Color::BLACK,
                CONTEXT_LAYER,
            );
            self.theme_rect(
                context_bounds.min_x - p_left,
                context_bounds.min_y - p_top,
                context_bounds.width() + p_horizontal,
                context_bounds.height() + p_vertical,
                CONTEXT_LAYER + 1,
                self.theme.context_background.clone(),
            );

            if !self.mouse.pressed.is_empty() && !self.contains_mouse(id) {
                #[cfg(feature = "tracing")]
                tracing::debug!("Closing context menu over {parent_id:?}");
                state.open = false;
            }

            // do not count the context menu in parent widgets, when calculating bounds
            self.ui_state
                .rect_history
                .resize_with(history_start, || unreachable!());
            self.ui_state.scissor_idx = scissor;
            self.ui_state.layer = old_layer;
            self.ui_state.scissor_idx = old_scissor;
            self.ui_state.bounds = old_bounds;
        } else {
            let right_click = contains_mouse
                && self.mouse.just_released.contains(&MouseButton::Right)
                && !self.is_context_menu_open();
            if right_click || (pending_open && state.context_size.is_none()) {
                // The callback is FnOnce, so we cannot measure and render it twice.
                // Measure on the opening frame (which was not drawn previously),
                // then discard the draw commands. The next frame opens at its final size.
                state.open = true;
                if right_click {
                    state.offset = IVec2::new(
                        self.mouse.cursor_position.x as i32,
                        self.mouse.cursor_position.y as i32,
                    );
                }
                let outline_size = 2;
                let [l, r, t, b] = self
                    .theme
                    .padding
                    .as_abs(self.ui_state.bounds.width(), self.ui_state.bounds.height());
                let margins = [
                    l + r + outline_size,
                    l + r + outline_size,
                    t + b + outline_size,
                    t + b + outline_size,
                ];
                let bounds = popup_bounds(
                    state.offset,
                    self.ui_state.viewport.size(),
                    self.ui_state.viewport,
                    margins,
                );
                let old_bounds = mem::replace(&mut self.ui_state.bounds, bounds);
                let old_scissor = mem::replace(&mut self.ui_state.scissor_idx, 0);
                let old_layer = mem::replace(&mut self.ui_state.layer, CONTEXT_LAYER + 2);
                let history = self.ui_state.rect_history.len();
                let child_ids = self.ui_state.widget_ids.len();
                let colors = self.ui_state.color_rects.len();
                let textures = self.ui_state.texture_rects.len();
                let texts = self.ui_state.text_rects.len();
                self.children_content(|ui| context_menu(ui, &mut state));
                state.context_size = Some(self.history_bounding_rect(history).size());
                self.ui_state.color_rects.truncate(colors);
                self.ui_state.texture_rects.truncate(textures);
                self.ui_state.text_rects.truncate(texts);
                let measured_ids: Vec<_> = self.ui_state.widget_ids[child_ids..].to_vec();
                for id in measured_ids {
                    self.ui_state.next_bounding_boxes.remove(&id);
                }
                self.ui_state.rect_history.truncate(history);
                self.ui_state.bounds = old_bounds;
                self.ui_state.scissor_idx = old_scissor;
                self.ui_state.layer = old_layer;
            }
        }

        let open = state.open;
        if open {
            self.next_ids
                .push(parent_id, self.ui_state.layer)
                .add_flag(InteractionFlag::ContextMenu);
        }

        ContextMenuResponse {
            open,
            inner: resp,
            ui: self,
            id: parent_id,
        }
    }

    /// return the next state, might be the same as the input
    pub fn toggle(&mut self, mut option: bool) -> Response<bool> {
        const SIZE: i32 = 20;

        let toggle_rect = layout_rect(RectLayoutDescriptor {
            width: SIZE * 2,
            height: SIZE,
            padding: Some(self.theme.padding),
            dir: self.ui_state.layout_dir,
            bounds: self.ui_state.bounds,
        });

        let WidgetInfo {
            id,
            is_hovered,
            mut is_active,
            ..
        } = self.begin_widget();

        let state = self.get_memory_or_default::<ToggleState>(id);

        let layer = self.push_layer();

        if is_active {
            is_active = false;
            if self.mouse_up() {
                if is_hovered {
                    option = !option;
                    // only mark this widget active in the response if the value has changed
                    is_active = true;
                }
            } else {
                self.set_active(id);
            }
        } else if self.is_top_hovered(id) && !self.is_anything_dragged() && self.mouse_down() {
            self.set_active(id);
        }
        self.color_rect_from_rect_with_outline(
            toggle_rect,
            self.theme.secondary_color,
            self.ui_state.layer,
            Color::BLACK,
            1,
        );

        let pip_size = toggle_rect.width() / 2;
        let mut button_rect = toggle_rect;
        button_rect.max_x -= pip_size;

        let mut s = state.borrow_mut();
        let desired = if option { pip_size } else { 0 };
        let offset = (desired - s.offset_x) / 2;
        s.offset_x += offset;
        button_rect.offset_x(s.offset_x);

        if !option {
            button_rect.shrink_x(3);
            button_rect.shrink_y(3);
        }

        self.color_rect_from_rect(
            button_rect,
            self.theme.primary_color,
            self.ui_state.layer + 1,
        );

        self.ui_state.layer = layer;

        self.submit_rect(id, toggle_rect, None);
        Response {
            id,
            hovered: is_hovered,
            active: is_active,
            rect: toggle_rect,
            inner: option,
        }
    }

    pub fn select<'b, T>(&mut self, current: &'b T, options: &'b [T]) -> SelectResponse
    where
        &'b T: Eq + Display,
    {
        let resp = self.button(format!("{}", current));

        let parent_id = resp.id;

        let WidgetInfo { id, .. } = self.begin_widget();

        let mut state = self
            .get_memory_or_default::<ContextMenuState>(id)
            .borrow_mut();

        if resp.pressed() {
            self.set_context_menu(resp.id);
        }
        state.offset = IVec2::new(resp.rect.min_x, resp.rect.max_y);

        state.open = self.has_context_menu(parent_id);
        let mut selected = None;
        if state.open {
            // Measure before drawing: a viewport-sized opening frame would visibly
            // shrink to the options' size on the following frame.
            let labels: Vec<String> = options.iter().map(|t| t.to_string()).collect();
            let mut content_size = IVec2::ZERO;
            let available = self.ui_state.viewport.size();
            let [left, right, top, bottom] = self.theme.padding.as_abs(available.x, available.y);
            for label in &labels {
                let mut text_size = IVec2::ZERO;
                for line in label.split('\n').filter(|line| !line.is_empty()) {
                    let (_, shape) =
                        self.shape_and_draw_line(line.to_owned(), self.theme.font_size as u32);
                    text_size.x = text_size.x.max(shape.texture.width() as i32 + 1);
                    text_size.y += shape.texture.height() as i32 + 1;
                }
                let width = match self.theme.button_width {
                    WrapperSize::Content => text_size.x + 2 * self.theme.text_padding as i32,
                    WrapperSize::Size(coord) => coord.as_absolute(available.x),
                };
                let height = match self.theme.button_height {
                    WrapperSize::Content => text_size.y + 2 * self.theme.text_padding as i32,
                    WrapperSize::Size(coord) => coord.as_absolute(available.y),
                };
                content_size.x = content_size.x.max(width + left + right);
                content_size.y += height + top + bottom;
            }
            let bar_size = self.theme.scroll_bar_size as i32;
            let desired_size = IVec2::new(
                content_size.x.max(resp.rect.width()) + bar_size,
                content_size.y + bar_size,
            );
            let history_start = self.ui_state.rect_history.len();
            let old_layer = mem::replace(&mut self.ui_state.layer, CONTEXT_LAYER + 2);
            let old_bounds = self.ui_state.bounds;
            let old_scissor = mem::replace(&mut self.ui_state.scissor_idx, 0);

            let outline_size = 2;
            let [p_left, p_right, p_top, p_bot] = self
                .theme
                .padding
                .as_abs(self.ui_state.bounds.width(), self.ui_state.bounds.height());
            let p_horizontal = p_left + p_right;
            let p_vertical = p_bot + p_top;

            let bounds = popup_bounds(
                state.offset,
                desired_size,
                self.ui_state.viewport,
                [
                    p_horizontal + outline_size,
                    p_horizontal + outline_size,
                    p_vertical + outline_size,
                    p_vertical + outline_size,
                ],
            );

            let new_bounds = mem::replace(&mut self.ui_state.bounds, bounds);

            let scissor = self.push_scissor(UiRect {
                min_x: bounds.min_x - p_horizontal - outline_size,
                min_y: bounds.min_y - p_vertical - outline_size,
                max_x: bounds.max_x + p_horizontal + outline_size,
                max_y: bounds.max_y + p_vertical + outline_size,
            });

            ///////////////////////
            self.children_content(|ui| {
                ui.scroll_area(
                    ScrollDescriptor {
                        width: Some(UiCoord::Percent(100)),
                        height: Some(UiCoord::Percent(100)),
                    },
                    |ui| {
                        ui.vertical(None, |ui| {
                            // TODO: highlight if matches current
                            for (i, label) in labels.iter().enumerate() {
                                if ui.button(label.as_str()).pressed() {
                                    selected = Some(i);
                                    state.open = false;
                                }
                            }
                        });
                    },
                );
            });
            ///////////////////////
            self.ui_state.bounds = new_bounds;

            let context_bounds = self.history_bounding_rect(history_start);

            let mut bounds = context_bounds;
            bounds = bounds.grow_over_point(
                context_bounds.min_x - p_left - outline_size,
                context_bounds.min_y - p_top - outline_size,
            );
            bounds = bounds.grow_over_point(
                context_bounds.max_x + p_right + outline_size,
                context_bounds.max_y + p_bot + outline_size,
            );
            self.submit_rect(id, bounds, self.theme.padding);
            if self.contains_mouse(id) {
                self.next_ids
                    .push(id, CONTEXT_LAYER)
                    .add_flag(InteractionFlag::Hovered);
            }

            self.color_rect(
                bounds.min_x,
                bounds.min_y,
                bounds.width(),
                bounds.height(),
                Color::BLACK,
                CONTEXT_LAYER,
            );
            self.theme_rect(
                context_bounds.min_x - p_left,
                context_bounds.min_y - p_top,
                context_bounds.width() + p_horizontal,
                context_bounds.height() + p_vertical,
                CONTEXT_LAYER + 1,
                self.theme.context_background.clone(),
            );

            if !self.mouse.pressed.is_empty() && !self.contains_mouse(id) {
                #[cfg(feature = "tracing")]
                tracing::debug!("Closing context menu over {parent_id:?}");
                state.open = false;
            }

            // do not count the context menu in parent widgets, when calculating bounds
            self.ui_state
                .rect_history
                .resize_with(history_start, || unreachable!());
            self.ui_state.scissor_idx = scissor;
            self.ui_state.layer = old_layer;
            self.ui_state.scissor_idx = old_scissor;
            self.ui_state.bounds = old_bounds;
        }

        let open = state.open;
        if open {
            self.next_ids
                .push(parent_id, self.ui_state.layer)
                .add_flag(InteractionFlag::ContextMenu);
        }

        SelectResponse {
            inner: resp.map_unit(),
            selected,
        }
    }

    pub fn context_menu<'b>(
        &'b mut self,
        contents: impl FnOnce(&mut Self) + 'b,
        context_menu: impl FnOnce(&mut Self, &mut ContextMenuState) + 'b,
    ) -> ContextMenuResponse<'b, 'a> {
        let WidgetInfo { id, is_hovered, .. } = self.begin_widget();

        let history_start = self.ui_state.rect_history.len();
        ///////////////////////
        self.children_content(contents);
        ///////////////////////
        let content_bounds = self.submit_rect_group(id, history_start);

        let resp = Response {
            hovered: is_hovered,
            active: false, // the root element is never active
            rect: content_bounds,
            inner: (),
            id,
        };

        self.context_menu_from_response(resp, context_menu)
    }

    /// pos is the offset of the context_menu in screen space.
    /// if pos is None, then the context menu is opened at the cursor position
    pub fn open_context_menu(&mut self, id: UiId, pos: Option<IVec2>) {
        let offset = pos.unwrap_or_else(|| {
            let cur_pos = self.mouse.cursor_position;
            IVec2::new(cur_pos.x as i32, cur_pos.y as i32)
        });
        let mut state = self
            .get_memory_or_default::<ContextMenuState>(id)
            .borrow_mut();
        state.open = true;
        state.offset = offset;
        state.context_size = None;
        self.next_ids
            .push(id, CONTEXT_LAYER)
            .add_flag(InteractionFlag::ContextMenu);
    }

    pub fn close_context_menu(&mut self, id: UiId) {
        if let Some(m) = self.get_memory::<ContextMenuState>(id) {
            let mut m = m.borrow_mut();
            m.open = false;
            self.next_ids
                .push(id, self.ui_state.layer)
                .remove_flag(InteractionFlag::ContextMenu);
        }
    }

    pub fn allocate_area(
        &mut self,
        AreaDescriptor {
            width,
            height,
            scroll_on_overflow: _,
        }: AreaDescriptor,
        contents: impl FnOnce(&mut Self),
    ) {
        let WidgetInfo { id, .. } = self.begin_widget();
        let bounds = self.padd_bounds();

        let width = width.as_absolute(bounds.width());
        let height = height.as_absolute(bounds.height());

        self.ui_state.bounds.resize_w(width);
        self.ui_state.bounds.resize_h(height);
        let min_x = self.ui_state.bounds.min_x;
        let min_y = self.ui_state.bounds.min_y;
        self.ui_state.bounds.offset_x(bounds.min_x - min_x);
        self.ui_state.bounds.offset_y(bounds.min_y - min_y);

        let target_bounds = self.ui_state.bounds;
        let scissor = self.push_scissor(target_bounds);

        self.children_content(contents);

        self.ui_state.bounds = bounds;
        self.ui_state.scissor_idx = scissor;

        self.submit_rect(id, target_bounds, self.theme.padding);
    }

    /// Add a margin around the inner contents
    pub fn margin(&mut self, m: Padding, contents: impl FnOnce(&mut Self)) {
        let WidgetInfo { id, .. } = self.begin_widget();
        // Content is the parent bounds inset by `m` on every side.
        let original_bounds = self.padd_bounds_impl(m);

        let history_start = self.ui_state.rect_history.len();

        self.children_content(contents);

        self.ui_state.bounds = original_bounds;

        let bounds = self.history_bounding_rect(history_start);
        self.submit_rect(id, padded_rect(m, bounds, self.ui_state.layout_dir), None);
    }

    /// Add background to the widget. If background is None, then the Theme background is used
    pub fn background(&mut self, background: Option<ThemeEntry>, contents: impl FnOnce(&mut Self)) {
        let WidgetInfo { id, .. } = self.begin_widget();
        let history_start = self.ui_state.rect_history.len();
        let layer = self.push_layer();

        self.children_content(contents);

        self.ui_state.layer = layer;

        let bounds = self.history_bounding_rect(history_start);
        self.theme_rect(
            bounds.min_x,
            bounds.min_y,
            bounds.width(),
            bounds.height(),
            layer,
            background.unwrap_or_else(|| self.theme.background.clone()),
        );
        self.submit_rect(id, bounds, self.theme.padding);
    }

    /// A child widget that represents a fork in the UI tree
    pub fn child(&mut self, contents: impl FnOnce(&mut Self, WidgetInfo)) {
        let info = self.begin_widget();
        let id = info.id;
        self.children_content(|ui| contents(ui, info));
        self.submit_widget(id);
    }

    fn children_content(&mut self, contents: impl FnOnce(&mut Self)) {
        let layer = self.push_layer();
        self.push_child();
        contents(self);
        self.pop_child();
        self.ui_state.layer = layer;
    }

    /// Like [child](Ui::child), but also submits the rect for the children
    pub fn group(&mut self, contents: impl FnOnce(&mut Self, WidgetInfo)) {
        let WidgetInfo { id, .. } = self.begin_widget();
        let history_start = self.ui_state.rect_history.len();
        self.child(contents);
        let bounds = self.history_bounding_rect(history_start);
        self.submit_rect(id, bounds, self.theme().padding);
    }

    pub fn tooltip(&mut self, desc: TooltipDescriptor) -> Response<()> {
        // A tooltip only contains a label, so its final size can be measured
        // before drawing; unlike arbitrary context menu callbacks it needs no
        // hidden measurement frame.
        let mut text_width = 0;
        let mut text_height = 0;
        let text_padding = self.theme.text_padding as i32;
        for line in desc.label.split('\n').filter(|line| !line.is_empty()) {
            let (_, shape) = self.shape_and_draw_line(line.to_owned(), self.theme.font_size as u32);
            text_width = text_width.max(shape.texture.width() as i32 + text_padding);
            text_height += shape.texture.height() as i32;
        }
        let natural = IVec2::new(
            text_width + 2 * text_padding,
            text_height + 2 * text_padding,
        );
        let viewport = self.ui_state.viewport;
        let overflow = natural.x > viewport.width() || natural.y > viewport.height();
        let bar = self.theme.scroll_bar_size as i32;
        let desired = natural
            + if overflow {
                IVec2::splat(bar)
            } else {
                IVec2::ZERO
            };
        let bounds = popup_bounds(IVec2::new(desc.x, desc.y), desired, viewport, [0; 4]);
        let content_bounds = UiRect {
            min_x: bounds.min_x,
            min_y: bounds.min_y,
            max_x: (bounds.max_x).max(bounds.min_x + 2),
            max_y: (bounds.max_y).max(bounds.min_y + 2),
        };
        let old_bounds = mem::replace(&mut self.ui_state.bounds, content_bounds);
        let old_scissor = mem::replace(&mut self.ui_state.scissor_idx, 0);
        let old_layer = mem::replace(&mut self.ui_state.layer, CONTEXT_LAYER + 2);
        let history_start = self.ui_state.rect_history.len();
        let ids = self.ui_state.widget_ids.len();
        let WidgetInfo { id, is_hovered, .. } = self.begin_widget();

        self.with_outline(
            OutlineDescriptor {
                outline_color: Color::BLACK,
                outline_radius: 1,
            },
            |ui| {
                ui.children_content(|ui| {
                    if overflow && content_bounds.width() > bar && content_bounds.height() > bar {
                        ui.scroll_area(
                            ScrollDescriptor {
                                width: Some(UiCoord::Percent(100)),
                                height: Some(UiCoord::Percent(100)),
                            },
                            |ui| {
                                ui.label(desc.label);
                            },
                        );
                    } else {
                        ui.label(desc.label);
                    }
                });
            },
        );

        // Tooltips do not participate in their parent's layout or hit testing.
        let tooltip_ids: Vec<_> = self.ui_state.widget_ids[ids..].to_vec();
        for id in tooltip_ids {
            self.ui_state.next_bounding_boxes.remove(&id);
        }
        self.ui_state.scissor_idx = old_scissor;
        self.ui_state.rect_history.truncate(history_start);
        self.ui_state.bounds = old_bounds;
        self.ui_state.layer = old_layer;
        Response {
            hovered: is_hovered,
            active: false,
            rect: bounds,
            inner: (),
            id,
        }
    }

    pub fn with_tooltip(&mut self, contents: impl FnOnce(&mut Self), label: &str) {
        let WidgetInfo { id, .. } = self.begin_widget();
        let history_start = self.ui_state.rect_history.len();
        self.children_content(contents);
        let bounds = self.history_bounding_rect(history_start);

        self.submit_rect(id, bounds, self.theme.padding);

        let mut state = self.get_memory_or_default::<TooltipState>(id).borrow_mut();

        if self.contains_mouse(id) {
            state.hovered_seconds += self.delta_time.0.as_secs_f32();
            if state.hovered_seconds > 0.8 {
                let mouse = self.mouse.cursor_position;

                let pos = state
                    .anchor
                    .get_or_insert(IVec2::new(mouse.x as i32, mouse.y as i32 + 10));

                self.children_content(|ui| {
                    ui.tooltip(TooltipDescriptor {
                        x: pos.x,
                        y: pos.y,
                        label,
                    });
                });
            }
        } else {
            state.hovered_seconds = 0.0;
            state.anchor.take();
        }
    }

    pub fn with_width(&mut self, width: UiCoord, contents: impl FnOnce(&mut Self)) {
        let WidgetInfo { id, .. } = self.begin_widget();

        let width = width.as_absolute(self.ui_state.bounds.width());
        let original_bounds = self.ui_state.bounds;
        let layout_dir = self.ui_state.layout_dir;
        set_bounds_to_width(&mut self.ui_state.bounds, width, layout_dir);

        let history_start = self.ui_state.rect_history.len();
        self.children_content(contents);
        let mut bounds = self.history_bounding_rect(history_start);

        set_bounds_to_width(&mut bounds, width, layout_dir);

        self.submit_rect(id, bounds, None);

        self.ui_state.bounds = original_bounds;
    }

    pub fn with_height(&mut self, height: UiCoord, contents: impl FnOnce(&mut Self)) {
        let WidgetInfo { id, .. } = self.begin_widget();

        let height = height.as_absolute(self.ui_state.bounds.height());
        let original_bounds = self.ui_state.bounds;
        let layout_dir = self.ui_state.layout_dir;
        set_bounds_to_height(&mut self.ui_state.bounds, height, layout_dir);

        let history_start = self.ui_state.rect_history.len();
        self.children_content(contents);
        let mut bounds = self.history_bounding_rect(history_start);

        set_bounds_to_height(&mut bounds, height, layout_dir);

        self.submit_rect(id, bounds, None);

        self.ui_state.bounds = original_bounds;
    }

    pub fn width_box_size(
        &mut self,
        width: WrapperSize,
        height: WrapperSize,
        contents: impl FnOnce(&mut Self),
    ) {
        let WidgetInfo { id, .. } = self.begin_widget();

        let width = width
            .as_size()
            .map(|x| x.as_absolute(self.ui_state.bounds.width()));
        let height = height
            .as_size()
            .map(|x| x.as_absolute(self.ui_state.bounds.height()));
        let original_bounds = self.ui_state.bounds;
        let layout_dir = self.ui_state.layout_dir;
        if let Some(width) = width {
            set_bounds_to_width(&mut self.ui_state.bounds, width, layout_dir);
        }
        if let Some(height) = height {
            set_bounds_to_height(&mut self.ui_state.bounds, height, layout_dir);
        }

        let history_start = self.ui_state.rect_history.len();
        self.children_content(contents);
        let mut bounds = self.history_bounding_rect(history_start);

        if let Some(width) = width {
            set_bounds_to_width(&mut bounds, width, layout_dir);
        }
        if let Some(height) = height {
            set_bounds_to_height(&mut bounds, height, layout_dir);
        }

        self.submit_rect(id, bounds, None);

        self.ui_state.bounds = original_bounds;
    }
}

fn advance_layout_bounds(bounds: &mut UiRect, dir: LayoutDirection, rect: UiRect) {
    // Collapse exhausted space at the cursor instead of clamping the cursor back.
    match dir {
        LayoutDirection::TopDown(_) => {
            bounds.min_y = rect.max_y;
            bounds.max_y = bounds.max_y.max(bounds.min_y);
        }
        LayoutDirection::LeftRight(_) => {
            bounds.min_x = rect.max_x;
            bounds.max_x = bounds.max_x.max(bounds.min_x);
        }
        LayoutDirection::BottomUp(_) => {
            bounds.max_y = rect.min_y;
            bounds.min_y = bounds.min_y.min(bounds.max_y);
        }
        LayoutDirection::RightLeft(_) => {
            bounds.max_x = rect.min_x;
            bounds.min_x = bounds.min_x.min(bounds.max_x);
        }
        LayoutDirection::Center => {}
    }
}

fn layout_rect(desc: RectLayoutDescriptor) -> UiRect {
    let bounds = desc.bounds;
    let mut rect = UiRect {
        min_x: bounds.min_x,
        min_y: bounds.min_y,
        max_x: bounds.min_x + desc.width,
        max_y: bounds.min_y + desc.height,
    };
    let [p_left, p_right, p_top, p_bot] = desc
        .padding
        .map(|p| p.as_abs(bounds.width(), bounds.height()))
        .unwrap_or_default();

    match desc.dir {
        LayoutDirection::TopDown(hor) => {
            rect.min_y = bounds.min_y + p_top;
            rect.max_y = rect.min_y + desc.height;
            rect = align_horizontal(hor, rect, bounds);
        }
        LayoutDirection::BottomUp(hor) => {
            rect.max_y = bounds.max_y - p_bot;
            rect.min_y = rect.max_y - desc.height;
            rect = align_horizontal(hor, rect, bounds);
        }
        LayoutDirection::LeftRight(ver) => {
            rect.min_x = bounds.min_x + p_left;
            rect.max_x = rect.min_x + desc.width;
            rect = align_vertical(ver, rect, bounds);
        }
        LayoutDirection::RightLeft(ver) => {
            rect.max_x = bounds.max_x - p_right;
            rect.min_x = rect.max_x - desc.width;
            rect = align_vertical(ver, rect, bounds);
        }
        LayoutDirection::Center => {
            rect = align_vertical(VerticalAlignment::Center, rect, bounds);
            rect = align_horizontal(HorizontalAlignment::Center, rect, bounds);
        }
    }

    rect
}

fn align_horizontal(alignment: HorizontalAlignment, mut rect: UiRect, bounds: UiRect) -> UiRect {
    let delta = match alignment {
        HorizontalAlignment::Left => bounds.min_x - rect.min_x,
        HorizontalAlignment::Right => bounds.max_x - rect.max_x,
        HorizontalAlignment::Center => bounds.center_x() - rect.center_x(),
    };
    rect.offset_x(delta);
    rect
}

fn align_vertical(alignment: VerticalAlignment, mut rect: UiRect, bounds: UiRect) -> UiRect {
    let delta = match alignment {
        VerticalAlignment::Top => bounds.min_y - rect.min_y,
        VerticalAlignment::Bottom => bounds.max_y - rect.max_y,
        VerticalAlignment::Center => bounds.center_y() - rect.center_y(),
    };
    rect.offset_y(delta);
    rect
}

pub struct RectLayoutDescriptor {
    pub width: i32,
    pub height: i32,
    pub padding: Option<Padding>,
    pub dir: LayoutDirection,
    pub bounds: UiRect,
}

pub struct TooltipDescriptor<'a> {
    pub x: i32,
    pub y: i32,
    pub label: &'a str,
}

#[derive(Debug, Default)]
pub struct TooltipState {
    pub hovered_seconds: f32,
    pub anchor: Option<IVec2>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Padding {
    pub left: Option<UiCoord>,
    pub right: Option<UiCoord>,
    pub top: Option<UiCoord>,
    pub bottom: Option<UiCoord>,
}

impl Padding {
    pub const ZERO: Self = Padding {
        left: Some(UiCoord::Absolute(0)),
        right: Some(UiCoord::Absolute(0)),
        top: Some(UiCoord::Absolute(0)),
        bottom: Some(UiCoord::Absolute(0)),
    };

    /// Combine two padding structs. If a given padding field is Some in `self`, then it is selected,
    /// else the corresponding field in `other` is selected
    pub fn or(self, other: Padding) -> Self {
        Self {
            left: self.left.or(other.left),
            right: self.right.or(other.right),
            top: self.top.or(other.top),
            bottom: self.bottom.or(other.bottom),
        }
    }

    pub fn splat(p: impl Into<UiCoord>) -> Self {
        let p = p.into();
        Padding {
            left: Some(p),
            right: Some(p),
            top: Some(p),
            bottom: Some(p),
        }
    }

    pub fn from_horizontal(c: impl Into<UiCoord>) -> Self {
        let c = c.into();
        Padding {
            left: Some(c),
            right: Some(c),
            ..Default::default()
        }
    }

    pub fn horizonal(self, max_horizontal: i32) -> i32 {
        self.left
            .map(|c| c.as_absolute(max_horizontal))
            .unwrap_or(0)
            + self
                .right
                .map(|c| c.as_absolute(max_horizontal))
                .unwrap_or(0)
    }

    pub fn from_vertical(c: impl Into<UiCoord>) -> Self {
        let c = c.into();
        Padding {
            top: Some(c),
            bottom: Some(c),
            ..Default::default()
        }
    }

    pub fn vertical(self, max_vertical: i32) -> i32 {
        self.top.map(|c| c.as_absolute(max_vertical)).unwrap_or(0)
            + self
                .bottom
                .map(|c| c.as_absolute(max_vertical))
                .unwrap_or(0)
    }

    /// return left,right,top,bottom
    pub fn as_abs(self, max_horizontal: i32, max_vertical: i32) -> [i32; 4] {
        [
            self.left
                .map(|c| c.as_absolute(max_horizontal))
                .unwrap_or(0),
            self.right
                .map(|c| c.as_absolute(max_horizontal))
                .unwrap_or(0),
            self.top.map(|c| c.as_absolute(max_vertical)).unwrap_or(0),
            self.bottom
                .map(|c| c.as_absolute(max_vertical))
                .unwrap_or(0),
        ]
    }
}

pub struct ContextMenuResponse<'a, 'b> {
    pub open: bool,
    pub inner: Response<()>,
    ui: &'a mut Ui<'b>,
    id: UiId,
}

impl<'a, 'b> ContextMenuResponse<'a, 'b> {
    pub fn close(&mut self) {
        if self.open {
            let mem = self.ui.get_memory_or_default::<ContextMenuState>(self.id);
            mem.borrow_mut().open = false;
        }
    }
}

#[derive(Debug, Default)]
pub struct ContextMenuState {
    pub open: bool,
    pub offset: IVec2,
    pub context_size: Option<IVec2>,
}

#[derive(Debug, Default)]
pub struct DragState {
    pub drag_start: PhysicalPosition<f64>,
    pub content_rect: UiRect,
    pub pos: IVec2,
    pub dragged: bool,
}

impl DragState {
    pub fn drag_anchor(&self) -> IVec2 {
        IVec2::new(self.content_rect.min_x, self.content_rect.min_y)
    }
}

#[derive(Debug)]
pub struct DragResponse {
    pub is_being_dragged: bool,
    pub inner: Response<()>,
}

#[derive(Debug)]
pub struct DropResponse {
    pub dropped: bool,
    pub inner: Response<()>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DropState {
    pub id: UiId,
    pub dragged: UiId,
    pub dropped: bool,
    pub hovered: bool,
}

/// If a field is None, then the area does not scroll on that axis
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollDescriptor {
    pub width: Option<UiCoord>,
    pub height: Option<UiCoord>,
}

type IdxType = u32;
const SENTINEL: IdxType = !0;

#[derive(Debug, Clone, Copy, Default)]
pub struct WidgetProperties {
    children: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UiId {
    parent: IdxType,
    uid: IdxType,
}

impl UiId {
    pub const SENTINEL: UiId = Self {
        parent: SENTINEL,
        uid: SENTINEL,
    };
}

impl Default for UiId {
    fn default() -> Self {
        Self::SENTINEL
    }
}

#[derive(Debug)]
pub struct Response<T> {
    pub hovered: bool,
    pub active: bool,
    pub rect: UiRect,
    pub inner: T,
    pub id: UiId,
}

impl<T> Response<T> {
    pub fn as_ref(&self) -> Response<&T> {
        Response {
            hovered: self.hovered,
            active: self.active,
            rect: self.rect,
            id: self.id,
            inner: &self.inner,
        }
    }

    pub fn as_mut(&mut self) -> Response<&mut T> {
        Response {
            hovered: self.hovered,
            active: self.active,
            rect: self.rect,
            id: self.id,
            inner: &mut self.inner,
        }
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Response<U> {
        Response {
            hovered: self.hovered,
            active: self.active,
            rect: self.rect,
            id: self.id,
            inner: f(self.inner),
        }
    }

    pub fn map_unit(&self) -> Response<()> {
        Response {
            hovered: self.hovered,
            active: self.active,
            rect: self.rect,
            id: self.id,
            inner: (),
        }
    }

    pub fn context_menu<'a, 'b>(
        &self,
        ui: &'b mut Ui<'a>,
        context_menu: impl FnOnce(&mut Ui<'a>, &mut ContextMenuState) + 'b,
    ) -> ContextMenuResponse<'b, 'a> {
        ui.context_menu_from_response(self.map_unit(), context_menu)
    }
}

pub type ButtonResponse = Response<ButtonState>;

impl ButtonResponse {
    pub fn pressed(&self) -> bool {
        self.inner.pressed
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ButtonState {
    pub pressed: bool,
}

pub struct Columns<'a> {
    ctx: NonNull<Ui<'a>>,
    cols: u32,
    /// [x start, x end, offset][cols]
    dims: smallvec::SmallVec<[[i32; 3]; 8]>,
}

impl<'a> Columns<'a> {
    pub fn column(&mut self, i: u32, contents: impl FnOnce(&mut Ui)) {
        assert!(i < self.cols);
        self.span(i as usize..=i as usize, contents);
    }

    pub fn span(&mut self, span: impl RangeBounds<usize>, contents: impl FnOnce(&mut Ui)) {
        // setup
        let ctx = unsafe { self.ctx.as_mut() };
        let start = match span.start_bound() {
            std::ops::Bound::Included(i) => *i,
            std::ops::Bound::Excluded(i) => *i + 1,
            std::ops::Bound::Unbounded => 0,
        };
        let end = match span.end_bound() {
            std::ops::Bound::Included(i) => *i,
            std::ops::Bound::Excluded(i) => i.saturating_sub(1),
            std::ops::Bound::Unbounded => self.cols as usize - 1,
        };
        if start > end {
            return;
        }
        let bounds = ctx.ui_state.bounds;
        ctx.ui_state.bounds.min_x = self.dims[start][0];
        ctx.ui_state.bounds.max_x = self.dims[end][1];
        ctx.ui_state.bounds.min_y += self.dims[start][2];
        let w = ctx.ui_state.bounds.width();
        let layer = ctx.ui_state.layer;
        if ctx.theme.grid_row_border_height > 0 {
            ctx.color_rect(
                ctx.ui_state.bounds.min_x,
                ctx.ui_state.bounds.min_y,
                ctx.ui_state.bounds.width(),
                ctx.theme.grid_row_border_height,
                ctx.theme.grid_row_border_color,
                layer,
            );
        }
        let [_pleft, _pright, ptop, pbottom] =
            ctx.theme.padding.as_abs(bounds.width(), bounds.height());
        ctx.ui_state.bounds.min_y += ptop;
        ctx.ui_state.layer += 1;
        ctx.record_layer(ctx.ui_state.layer);
        ctx.push_child();
        ctx.begin_widget();
        let history_start = ctx.ui_state.rect_history.len();

        ///////////////////////
        contents(ctx);
        ///////////////////////

        // restore state
        ctx.pop_child();
        let rect = ctx.history_bounding_rect(history_start);
        ctx.ui_state.bounds.min_y = bounds.min_y;
        ctx.ui_state.bounds.max_y = bounds.max_y;
        if rect.width() > w && end as u32 + 1 < self.cols {
            let diff = rect.width() - w;
            for d in &mut self.dims[end + 1..] {
                d[0] += diff;
                d[1] += diff;
            }
        }
        for d in &mut self.dims[start..=end] {
            d[2] += rect.height() + ptop + pbottom;
        }
        ctx.ui_state.layer = layer;
    }

    pub fn label(&mut self, col: u32, contents: impl Into<String>) {
        let contents = contents.into();
        self.column(col, move |ui| {
            ui.label(contents);
        });
    }

    pub fn label_span(&mut self, span: impl RangeBounds<usize>, contents: impl Into<String>) {
        let contents = contents.into();
        self.span(span, move |ui| {
            ui.label(contents);
        });
    }

    /// Call after each row in the grid to ensure that rows align correctly.
    pub fn end_row(&mut self) {
        let offset = self.dims.iter().map(|x| x[2]).max().unwrap_or(0);
        for d in self.dims.iter_mut() {
            d[2] = offset;
        }
    }
}

fn begin_frame(
    mut ui: ResMut<UiState>,
    window_size: Res<crate::renderer::WindowSize>,
    mut next_inputs: ResMut<NextUiInputs>,
) {
    let ui = &mut *ui;

    ui.window_order.apply_raise();
    {
        let UiState {
            window_order,
            windows,
            next_window_base,
            ..
        } = &mut *ui;
        window_order
            .order
            .retain(|name| windows.get(name).map(|w| w.drawn).unwrap_or(false));

        let mut base = WINDOW_LAYER;
        for name in {
            let this = &window_order;
            this.order.iter().map(|n| n.as_str())
        } {
            let Some(state) = windows.get_mut(name) else {
                continue;
            };
            state.base = base;
            state.drawn = false;
            base = next_base(base, state.height);
        }
        *next_window_base = base;
    }

    ui.layout_dir = LayoutDirection::TopDown(HorizontalAlignment::Left);
    ui.root_hash = 0;
    ui.root_children = 0;
    ui.id_stack.clear();
    ui.widget_ids.clear();
    ui.widget_properties.clear();
    ui.rect_history.clear();
    ui.color_rects.clear();
    ui.text_rects.clear();
    ui.texture_rects.clear();
    mem::swap(&mut ui.next_bounding_boxes.0, &mut ui.last_bounding_boxes);
    ui.next_bounding_boxes.clear();
    let b = UiRect {
        min_x: 0,
        min_y: 0,
        max_x: window_size.width as i32,
        max_y: window_size.height as i32,
    };
    ui.bounds = b;
    ui.viewport = b;
    ui.scissors.clear();
    ui.scissors.push(b);
    ui.scissor_idx = 0;
    ui.layer = 0;
    next_inputs.0.clear();
}

query_collection! {
    pub struct Ui<'a> {
        ids: Res<'a, UiIds>,
        next_ids: ResMut<'a, NextUiIds>,
        ui_state: ResMut<'a, UiState>,
        texture_cache: ResMut<'a, TextTextureCache>,
        shaping_results: ResMut<'a, assets::Assets<ShapingResult>>,
        theme: ResMut<'a, Theme>,
        mouse: Res<'a, MouseInputs>,
        keyboard: Res<'a, KeyBoardInputs>,
        memory: ResMut<'a, UiMemory>,
        fonts: Res<'a, Assets<OwnedTypeFace>>,
        delta_time: Res<'a, DeltaTime>,
        tick: Res<'a, Tick>,
        ui_inputs: ResMut<'a, NextUiInputs>,
        pub clipboard: Option<Res<'a, clipboard_rs::ClipboardContext>>,
    }
}

query_collection! {
    /// Root of the UI used to instantiate UI containers
    pub struct UiRoot<'a> {
        ui: Ui<'a>,
    }
}

#[derive(Debug)]
struct WindowState {
    pos: IVec2,
    drag_anchor: IVec2,
    drag_start: PhysicalPosition<f64>,
    content_size: IVec2,
    size: IVec2,
    /// First layer of this window's band, assigned by `begin_frame`.
    base: u16,
    /// Layers this window used. Only ever grows.
    height: u16,
    /// Set while the window is drawn, cleared by `begin_frame`.
    drawn: bool,
}

pub struct WindowDescriptor<'a> {
    pub name: &'a str,
    pub show_title: bool,
    /// Initial window position
    pub pos: Option<IVec2>,
    /// Initial window size
    pub size: Option<IVec2>,
    /// Show the close button.
    /// On press returns [WindowResponse::close_requested]
    pub close_btn: bool,
}

impl<'a> Default for WindowDescriptor<'a> {
    fn default() -> Self {
        Self {
            name: "some window",
            show_title: true,
            pos: None,
            size: None,
            close_btn: false,
        }
    }
}

pub const WINDOW_LAYER: u16 = 100;
/// Layers of headroom added to a window's measured band height.
pub const WINDOW_LAYER_SLACK: u16 = 4;
/// Band height assumed for a window on the frame it is created.
pub const DEFAULT_WINDOW_HEIGHT: u16 = 8;
pub const CONTEXT_LAYER: u16 = 10000;
pub const DRAG_LAYER: u16 = 10000;

#[derive(Default, Debug)]
struct WindowAllocator {
    pub next: IVec2,
}

impl WindowAllocator {
    pub fn next_pos(&mut self, size: IVec2, bounds: UiRect) -> IVec2 {
        let res = self.next;
        if self.next.x + size.x < bounds.max_x {
            self.next.x += size.x;
        } else {
            self.next.y += size.y;
            self.next.x = bounds.min_x;
            if self.next.y > bounds.max_y {
                self.next.y = bounds.min_y;
            }
        }
        res
    }
}

pub struct WindowResponse {
    pub close_requested: bool,
}

impl<'a> UiRoot<'a> {
    pub fn window(
        &mut self,
        desc: WindowDescriptor,
        contents: impl FnOnce(&mut Ui),
    ) -> WindowResponse {
        let mut allocator = mem::take(&mut self.ui.ui_state.window_allocator);
        let mut next_window_base = self.ui.ui_state.next_window_base;
        let old_bounds = self.ui.ui_state.bounds;
        let state: &mut WindowState = self
            .ui
            .ui_state
            .windows
            .entry(desc.name.to_owned())
            .or_insert_with(|| {
                // TODO: allocate window
                let initial_size = IVec2::splat(200);
                let pos = allocator.next_pos(initial_size, old_bounds);
                WindowState {
                    pos: desc.pos.unwrap_or(pos),
                    size: desc.size.unwrap_or(initial_size),
                    drag_anchor: Default::default(),
                    drag_start: Default::default(),
                    content_size: IVec2::ZERO,
                    base: WINDOW_LAYER,
                    height: DEFAULT_WINDOW_HEIGHT,
                    drawn: true,
                }
            });

        let padding = self.ui.theme.window_padding as i32;
        let size = state.size + 2 * IVec2::splat(padding);
        let width = size.x;
        let height = size.y - self.ui.theme.window_title_height as i32;
        let bounds = UiRect {
            min_x: state.pos.x,
            min_y: state.pos.y + self.ui.theme.window_title_height as i32,
            max_x: state.pos.x + width,
            max_y: state.pos.y + self.ui.theme.window_title_height as i32 + height,
        };
        let title_bounds = UiRect {
            min_x: state.pos.x,
            min_y: state.pos.y,
            max_x: state.pos.x + width + 2 * padding,
            max_y: state.pos.y + self.ui.theme.window_title_height as i32,
        };

        let z = self.ui.ui_state.window_order.z_of(desc.name);

        if !self
            .ui
            .ui_state
            .window_order
            .order
            .iter()
            .any(|n| n == desc.name)
        {
            let state = self.ui.ui_state.windows.get_mut(desc.name).unwrap();
            state.base = next_window_base;
            next_window_base = next_base(next_window_base, state.height);
        }
        let base_layer = self.ui.ui_state.windows.get(desc.name).unwrap().base;
        let band_height = self.ui.ui_state.windows.get(desc.name).unwrap().height;
        self.ui.ui_state.max_layer = base_layer;

        self.ui.ui_state.root_hash = fnv_1a(desc.name.as_bytes());
        self.ui.ui_state.root_children = 0;
        self.ui.push_child();
        self.ui.begin_widget();

        let scissor = self.ui.ui_state.scissor_idx;

        let mut close_requested = false;

        self.ui.children_content(|ui| {
            ui.ui_state.layer = base_layer;
            // window background
            let window_bounds = UiRect {
                max_x: bounds.min_x + width + padding * 2,
                max_y: bounds.min_y + height + padding * 2,
                ..bounds
            };
            let cursor = ui.mouse.cursor_position;
            if ui.mouse.just_pressed.contains(&MouseButton::Left)
                && window_bounds
                    .grow_over(title_bounds)
                    .contains_point(cursor.x as i32, cursor.y as i32)
            {
                ui.ui_state.window_order.raise(z, desc.name);
            }
            ui.color_rect_with_outline(
                title_bounds.min_x,
                title_bounds.min_y,
                width + padding * 2,
                height + title_bounds.height() + padding * 2,
                Color::TRANSPARENT_BLACK,
                2,
                ui.theme.window_outline_color,
                base_layer,
            );
            ui.theme_rect(
                bounds.min_x,
                bounds.min_y,
                width + padding * 2,
                height + padding * 2,
                base_layer,
                ui.theme().window_background.clone(),
            );
            ///////////////////////
            // Title
            if desc.show_title {
                close_requested = window_title(&desc, title_bounds, base_layer, ui);
            }
            ///////////////////////
            ///////////////////////
            // Content
            let history = mem::take(&mut ui.ui_state.rect_history);
            {
                // push_scissor will clip the scissor to its parent scissor so we need to restore
                // the index before calling it
                ui.ui_state.scissor_idx = scissor;
                ui.push_scissor(bounds);
                let mut content_bounds = bounds;
                content_bounds.shrink_x(2 * padding);
                content_bounds.shrink_y(2 * padding);
                ui.ui_state.bounds = content_bounds;
                ui.ui_state.layer = base_layer + 2;
                ui.children_content(contents);
            }
            let child_history = mem::replace(&mut ui.ui_state.rect_history, history);
            let children_bounds = bounding_rect(&child_history);
            let state: &mut WindowState = ui.ui_state.windows.get_mut(desc.name).unwrap();
            state.drawn = true;
            let size = children_bounds.size();
            if size.x > state.content_size.x || size.y > state.content_size.y {
                state.content_size = size;
                state.size = size;
                state.size.y = (size.y).max(5) + ui.theme.window_title_height as i32;
            }
            ui.ui_state.scissor_idx = scissor;
            ui.window_decorators(window_bounds, &desc, base_layer, band_height);

            let measured =
                ui.ui_state.max_layer.saturating_sub(base_layer) + 1 + WINDOW_LAYER_SLACK;
            let state: &mut WindowState = ui.ui_state.windows.get_mut(desc.name).unwrap();
            state.height = state.height.max(measured);
        });
        ///////////////////////
        self.ui.ui_state.bounds = old_bounds;

        self.ui.ui_state.window_allocator = allocator;
        self.ui.ui_state.next_window_base = next_window_base;
        self.ui.pop_child();

        WindowResponse { close_requested }
    }

    pub fn panel(&mut self, desc: PanelDescriptor, contents: impl FnOnce(&mut Ui)) {
        let max_w = self.ui.ui_state.bounds.width();
        let max_h = self.ui.ui_state.bounds.height();
        let old_bounds = self.ui.ui_state.bounds;
        self.ui.ui_state.root_hash = fnv_1a_hash(&desc);
        self.ui.ui_state.root_children = 0;
        let WidgetInfo { id, .. } = self.ui.begin_widget();
        let mut state = self.ui.get_memory_or_default::<PanelState>(id).borrow_mut();
        if let ContainerSize::Coord(w) = desc.width {
            state.content_width = w.as_absolute(max_w);
        }
        if let ContainerSize::Coord(h) = desc.height {
            state.content_height = h.as_absolute(max_h);
        }

        let padding = desc.padding.unwrap_or(self.ui.theme.padding);
        let [left, right, top, bottom] = padding.as_abs(state.content_width, state.content_height);

        // the outer rect covers the panel including its padding.
        let mut outer_rect = old_bounds;
        outer_rect.resize_w(state.content_width);
        outer_rect.resize_h(state.content_height);

        match desc.horizonal {
            HorizontalAlignment::Left => {
                let delta = old_bounds.min_x - outer_rect.min_x;
                outer_rect.offset_x(delta);
            }
            HorizontalAlignment::Right => {
                let delta = old_bounds.max_x - outer_rect.max_x;
                outer_rect.offset_x(delta);
            }
            // resize_w keeps the rect centered
            HorizontalAlignment::Center => {}
        }
        match desc.vertical {
            VerticalAlignment::Top => {
                let delta = old_bounds.min_y - outer_rect.min_y;
                outer_rect.offset_y(delta);
            }
            VerticalAlignment::Bottom => {
                let delta = old_bounds.max_y - outer_rect.max_y;
                outer_rect.offset_y(delta);
            }
            // resize_h keeps the rect centered
            VerticalAlignment::Center => {}
        }

        let layout_dir = desc.content_layout.unwrap_or(self.ui.ui_state.layout_dir);
        // `layout_rect` only shifts the box along the flow axis, then pins the
        // cross axis to the unpadded edge. A horizontal or centered top panel
        // therefore kept `padding.top` out of the content context. Inset all
        // four sides so the context is the area inside the padding.
        let bounds = inset_rect(outer_rect, padding);

        let old_scissor = self.ui.push_scissor(bounds);
        let old_layer = self.ui.push_layer();

        self.ui.ui_state.bounds = bounds;
        let old_layout_dir = mem::replace(&mut self.ui.ui_state.layout_dir, layout_dir);

        let history_start = self.ui.ui_state.rect_history.len();

        ///////////////////////
        self.ui.children_content(contents);
        ///////////////////////

        self.ui.ui_state.layout_dir = old_layout_dir;

        let rect = self.ui.history_bounding_rect(history_start);

        // only Fit sizes follow the content, Coord sizes keep the size requested by the caller
        let background = UiRect {
            min_x: if desc.width == ContainerSize::Fit {
                rect.min_x - left
            } else {
                outer_rect.min_x
            },
            min_y: if desc.height == ContainerSize::Fit {
                rect.min_y - top
            } else {
                outer_rect.min_y
            },
            max_x: if desc.width == ContainerSize::Fit {
                rect.max_x + right
            } else {
                outer_rect.max_x
            },
            max_y: if desc.height == ContainerSize::Fit {
                rect.max_y + bottom
            } else {
                outer_rect.max_y
            },
        };

        if desc.width == ContainerSize::Fit && background.width() > 0 {
            state.content_width = background.width();
        }
        if desc.height == ContainerSize::Fit && background.height() > 0 {
            state.content_height = background.height();
        }

        self.ui.ui_state.scissor_idx = old_scissor;
        self.ui.theme_rect(
            background.min_x,
            background.min_y,
            background.width(),
            background.height(),
            self.ui.ui_state.layer,
            self.ui.theme.background.clone(),
        );

        self.ui.ui_state.layer = old_layer;
        self.ui.ui_state.bounds = old_bounds;
    }

    pub fn theme(&self) -> &Theme {
        &self.ui.theme
    }

    pub fn theme_mut(&mut self) -> &mut ResMut<'a, Theme> {
        &mut self.ui.theme
    }

    pub fn with_theme(&mut self, theme: Theme, contents: impl FnOnce(&mut Self)) {
        let t = mem::replace(&mut *self.ui.theme, theme);

        ///////////////////////
        contents(self);
        ///////////////////////

        *self.ui.theme = t;
    }

    pub fn with_theme_override(&mut self, theme: ThemeOverride, contents: impl FnOnce(&mut Self)) {
        let theme = theme.apply(&mut self.ui.theme);

        ///////////////////////
        contents(self);
        ///////////////////////

        theme.apply(&mut self.ui.theme);
    }

    /// key should be a unique index for each empty call in an application
    pub fn empty(&mut self, contents: impl FnOnce(&mut Ui)) {
        self.ui.ui_state.root_hash = fnv_1a(bytemuck::cast_slice(&[0xdeadbeefu32; 4]));
        self.ui.ui_state.root_children = 0;
        let old_bounds = self.ui.ui_state.bounds;
        let scissor = self.ui.push_scissor(old_bounds);
        let old_layer = self.ui.push_layer();

        ///////////////////////
        self.ui.children_content(contents);
        ///////////////////////
        self.ui.ui_state.layer = old_layer;
        self.ui.ui_state.bounds = old_bounds;
        self.ui.ui_state.scissor_idx = scissor;
    }
}

/// Return true if close was requested
fn window_title(
    desc: &WindowDescriptor<'_>,
    title_bounds: UiRect,
    base: u16,
    ui: &mut Ui<'_>,
) -> bool {
    ui.ui_state.bounds = title_bounds;
    ui.push_scissor(title_bounds);
    let WidgetInfo {
        id: title_id,
        is_active,
        ..
    } = ui.begin_widget();
    let height = ui.ui_state.windows.get(desc.name).unwrap().height;
    if is_active {
        if ui.mouse_down() {
            ui.set_active(title_id);
            ui.set_hovered(title_id);
            ui.next_ids
                .push(title_id, DRAG_LAYER)
                .add_flag(InteractionFlag::Dragged);
        }
        let state: &mut WindowState = ui.ui_state.windows.get_mut(desc.name).unwrap();

        let drag_anchor = state.drag_anchor;
        let drag_start = state.drag_start;

        let offset = IVec2::new(
            (ui.mouse.cursor_position.x - drag_start.x) as i32,
            (ui.mouse.cursor_position.y - drag_start.y) as i32,
        );

        state.pos = drag_anchor + offset;
    } else if !ui.is_anything_active()
        && ui.contains_mouse(title_id)
        && ui.is_top_hovered_window(base, height)
        && ui.mouse_down()
    {
        let state: &mut WindowState = ui.ui_state.windows.get_mut(desc.name).unwrap();
        state.drag_start = ui.mouse.cursor_position;
        state.drag_anchor = state.pos;
        ui.set_active(title_id);
    }
    let mut request_close = false;
    ui.with_theme_override(
        ThemeOverride::default().with_padding(Padding::from_horizontal(8)),
        |ui| {
            ui.horizontal(VerticalAlignment::Center, |ui| {
                ui.label(desc.name);
                if desc.close_btn {
                    ui.horizontal_rev(VerticalAlignment::Center, |ui| {
                        request_close = ui.button("X").pressed();
                    });
                }
            });
        },
    );

    ui.submit_rect(title_id, title_bounds, ui.theme.padding);
    ui.color_rect_from_rect(title_bounds, ui.theme.window_title_color, base);

    request_close
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UiScissor(pub UiRect);

// TODO: gc?
#[derive(Default)]
struct UiMemory(pub HashMap<(UiId, TypeId), ErasedMemoryEntry>);

unsafe impl Send for UiMemory {}
unsafe impl Sync for UiMemory {}

pub struct ErasedMemoryEntry {
    inner: *mut c_void,
    finalize: fn(&mut ErasedMemoryEntry),
}

impl Drop for ErasedMemoryEntry {
    fn drop(&mut self) {
        (self.finalize)(self);
    }
}

impl ErasedMemoryEntry {
    pub fn new<T>(value: T) -> Self {
        let inner: Box<RefCell<T>> = Box::new(RefCell::new(value));
        Self {
            inner: Box::into_raw(inner).cast(),
            finalize: |resource| unsafe {
                if !resource.inner.is_null() {
                    let _inner: Box<RefCell<T>> =
                        Box::from_raw(resource.inner.cast::<RefCell<T>>());
                    resource.inner = std::ptr::null_mut();
                }
            },
        }
    }

    /// # SAFETY
    /// Must be called with the same type as `new`
    pub unsafe fn as_inner<T>(&self) -> &RefCell<T> {
        unsafe { self.inner.cast::<RefCell<T>>().as_ref().unwrap() }
    }

    /// # SAFETY
    /// Must be called with the same type as `new`
    pub unsafe fn as_inner_ptr<T>(&self) -> NonNull<RefCell<T>> {
        let ptr = self.inner.cast();
        NonNull::new(ptr).unwrap()
    }

    /// # SAFETY
    /// Must be called with the same type as `new`
    pub unsafe fn into_inner<T>(mut self) -> Box<RefCell<T>> {
        unsafe {
            let inner: *mut RefCell<T> = self.inner.cast();
            self.inner = std::ptr::null_mut();
            Box::from_raw(inner)
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
struct ScrollState {
    /// goes from -1 to 0
    pub tx: f32,
    pub ty: f32,
    pub scroll_width: i32,
    pub scroll_height: i32,
}

/// Keep the popup (including its border and padding) inside the viewport.
fn popup_bounds(anchor: IVec2, desired_size: IVec2, viewport: UiRect, margins: [i32; 4]) -> UiRect {
    let [left, right, top, bottom] = margins;
    let min_x = viewport.min_x + left;
    let min_y = viewport.min_y + top;
    let max_x = (viewport.max_x - right).max(min_x);
    let max_y = (viewport.max_y - bottom).max(min_y);
    let width = desired_size.x.clamp(0, max_x - min_x);
    let height = desired_size.y.clamp(0, max_y - min_y);
    let x = anchor.x.clamp(min_x, max_x - width);
    let y = anchor.y.clamp(min_y, max_y - height);
    UiRect {
        min_x: x,
        min_y: y,
        max_x: x + width,
        max_y: y + height,
    }
}

fn bounding_rect(history: &[UiRect]) -> UiRect {
    if history.is_empty() {
        return Default::default();
    }

    let UiRect {
        mut min_x,
        mut min_y,
        mut max_x,
        mut max_y,
    } = history[0];

    for r in &history[1..] {
        min_x = min_x.min(r.min_x);
        max_x = max_x.max(r.max_x);

        min_y = min_y.min(r.min_y);
        max_y = max_y.max(r.max_y);
    }

    UiRect {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

fn draw_bounding_boxes(mut ui: UiRoot) {
    let mut boxes: Vec<_> = ui
        .ui
        .ui_state
        .next_bounding_boxes
        .0
        .iter()
        .map(|(k, v)| (*k, *v))
        .collect();
    boxes.sort_unstable_by_key(|(k, _)| *k);

    let ui = &mut ui.ui;
    let mut ancestry = Vec::new();
    'rects: for (id, rect) in boxes.into_iter() {
        {
            let mut id = id;
            ancestry.push(id);
            while id.parent != SENTINEL {
                let Some(i) = ui.ui_state.widget_ids.get(id.parent as usize) else {
                    continue 'rects;
                };
                id = *i;
                ancestry.push(id);
            }
        }
        let mut label = ancestry
            .drain(..)
            .rev()
            .fold(String::new(), |x, a| format!("{x}{}/", a.uid));
        label.pop(); // pop the last /
        let (handle, e) =
            ui.shape_and_draw_line(format!("{label} [{} {}]", rect.width(), rect.height()), 12);
        let pic = &e.texture;
        let line_width = pic.width() as i32;
        let line_height = pic.height() as i32;

        let color = {
            if ui.is_active(id) {
                Color::BLUE
            } else if ui.is_hovered(id) {
                Color::YELLOW
            } else {
                Color::BLACK
            }
        };

        ui.color_rect_with_outline(
            rect.min_x,
            rect.min_y,
            line_width,
            line_height,
            Color::from_rgba(0x0000008F),
            2,
            color,
            CONTEXT_LAYER + 100,
        );
        ui.text_rect(
            rect.min_x,
            rect.min_y,
            line_width,
            line_height,
            Color::WHITE,
            CONTEXT_LAYER + 101,
            handle,
        );
        ui.color_rect_with_outline(
            rect.min_x,
            rect.min_y,
            rect.width(),
            rect.height(),
            Color::from_rgba(0x00000000),
            2,
            Color::BLACK,
            CONTEXT_LAYER + 99,
        );
    }
}

#[inline]
fn div_half_ceil(n: i32) -> i32 {
    let d = n / 2;
    let r = n % 2;
    d + r
}

#[derive(Debug, Clone)]
struct TextInputState {
    cursor: usize,
    caret_timer: Timer,
    show_caret: bool,
    cursor_debounce: Timer,
    can_move: bool,
}

impl Default for TextInputState {
    fn default() -> Self {
        Self {
            cursor: Default::default(),
            caret_timer: Timer::new(Duration::from_millis(500), true),
            show_caret: false,
            cursor_debounce: Timer::new(Duration::from_millis(100), true),
            can_move: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InputResponse {
    pub changed: bool,
}

/// return the offset by which the rect was repositioned
pub fn align_rect(
    rect: &mut UiRect,
    bounds: &UiRect,
    horizontal: Option<HorizontalAlignment>,
    vertical: Option<VerticalAlignment>,
    padding: IVec2,
) -> IVec2 {
    let dx = match horizontal {
        Some(HorizontalAlignment::Left) => {
            let min_x = bounds.min_x + padding.x;
            min_x - rect.min_x
        }
        Some(HorizontalAlignment::Center) => bounds.center_x() - rect.center_x(),
        Some(HorizontalAlignment::Right) => {
            let max_x = bounds.max_x - padding.x;
            max_x - rect.max_x
        }
        None => 0,
    };

    let dy = match vertical {
        Some(VerticalAlignment::Top) => {
            let min_y = bounds.min_y + padding.y;
            min_y - rect.min_y
        }
        Some(VerticalAlignment::Center) => bounds.center_y() - rect.center_y(),
        Some(VerticalAlignment::Bottom) => {
            let max_y = bounds.max_y - padding.y;
            max_y - rect.max_y
        }
        None => 0,
    };

    rect.offset_x(dx);
    rect.offset_y(dy);

    IVec2::new(dx, dy)
}

struct InputStringDescriptor<'a> {
    content: &'a mut String,
    password: bool,
    multiline: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct OutlineDescriptor {
    pub outline_color: Color,
    pub outline_radius: u32,
}

impl Default for OutlineDescriptor {
    fn default() -> Self {
        Self {
            outline_color: Color::BLACK,
            outline_radius: 1,
        }
    }
}

#[derive(Debug)]
pub struct SelectResponse {
    pub inner: Response<()>,
    pub selected: Option<usize>,
}

#[derive(Default, Debug, Clone, Copy)]
pub enum WrapperSize {
    /// Size to content
    #[default]
    Content,
    Size(UiCoord),
}

impl From<UiCoord> for WrapperSize {
    fn from(value: UiCoord) -> Self {
        Self::Size(value)
    }
}

impl WrapperSize {
    /// Returns `true` if the wrapper size is [`Content`].
    ///
    /// [`Content`]: WrapperSize::Content
    #[must_use]
    pub fn is_content(&self) -> bool {
        matches!(self, Self::Content)
    }

    pub fn as_size(&self) -> Option<UiCoord> {
        if let Self::Size(v) = self {
            Some(*v)
        } else {
            None
        }
    }
}

pub struct ButtonDescriptor<'a> {
    pub payload: ButtonDescriptorPayload<'a>,
    pub width: Option<WrapperSize>,
    pub height: Option<WrapperSize>,
}

pub enum ButtonDescriptorPayload<'a> {
    Label(&'a str),
    OwnedLabel(String),
    Image(Handle<DynamicImage>),
}

impl<'a> ButtonDescriptor<'a> {
    pub fn as_str(&'a self) -> Option<&'a str> {
        self.payload.as_str()
    }

    pub fn with_width(mut self, size: impl Into<WrapperSize>) -> Self {
        self.width = Some(size.into());
        self
    }

    pub fn with_height(mut self, size: impl Into<WrapperSize>) -> Self {
        self.height = Some(size.into());
        self
    }
}
impl<'a> ButtonDescriptorPayload<'a> {
    pub fn as_str(&'a self) -> Option<&'a str> {
        match self {
            ButtonDescriptorPayload::Label(s) => Some(s),
            ButtonDescriptorPayload::OwnedLabel(s) => Some(s.as_str()),
            ButtonDescriptorPayload::Image(..) => None,
        }
    }

    pub fn as_desc(self) -> ButtonDescriptor<'a> {
        From::from(self)
    }
}

impl<'a> From<String> for ButtonDescriptor<'a> {
    fn from(value: String) -> Self {
        Self {
            payload: ButtonDescriptorPayload::OwnedLabel(value),
            width: None,
            height: None,
        }
    }
}
impl<'a> From<ButtonDescriptorPayload<'a>> for ButtonDescriptor<'a> {
    fn from(payload: ButtonDescriptorPayload<'a>) -> Self {
        Self {
            payload,
            width: None,
            height: None,
        }
    }
}

impl<'a> From<&'a String> for ButtonDescriptor<'a> {
    fn from(value: &'a String) -> Self {
        ButtonDescriptor::from(value.as_str())
    }
}
impl<'a> From<&'a str> for ButtonDescriptor<'a> {
    fn from(value: &'a str) -> Self {
        Self {
            payload: ButtonDescriptorPayload::Label(value),
            width: None,
            height: None,
        }
    }
}

pub struct WidgetInfo {
    pub id: UiId,
    pub parent: UiId,
    pub is_hovered: bool,
    pub is_active: bool,
    pub rect: UiRect,
}

#[derive(Debug, Default)]
struct WantsFocusState {
    consumed: bool,
}

fn gc_memory(mut memory: ResMut<UiMemory>, state: Res<UiState>) {
    let ids: HashSet<_> = state.widget_ids.iter().copied().collect();
    memory.0.retain(|(id, _), _| ids.contains(id));
}

#[derive(Debug, Default)]
pub struct AreaDescriptor {
    pub width: UiCoord,
    pub height: UiCoord,
    /// TODO: this is currently a placeholder and has no actual function
    pub scroll_on_overflow: bool,
}

fn padded_rect(padding: Padding, mut bounds: UiRect, dir: LayoutDirection) -> UiRect {
    let [left, right, top, bottom] = padding.as_abs(bounds.width(), bounds.height());
    bounds.min_x -= left;
    bounds.min_y -= top;
    bounds.max_x += right;
    bounds.max_y += bottom;

    // In scroll overflow, collapse at the padded leading edge instead of
    // moving the layout cursor back into the previous widget.
    if matches!(dir, LayoutDirection::RightLeft(_)) {
        bounds.min_x = bounds.min_x.min(bounds.max_x);
    } else {
        bounds.max_x = bounds.max_x.max(bounds.min_x);
    }
    if matches!(dir, LayoutDirection::BottomUp(_)) {
        bounds.min_y = bounds.min_y.min(bounds.max_y);
    } else {
        bounds.max_y = bounds.max_y.max(bounds.min_y);
    }

    bounds
}

/// Inset a fixed rectangle, keeping the collapse point inside it when padding exceeds its size.
fn inset_rect(bounds: UiRect, padding: Padding) -> UiRect {
    inset_layout_rect(bounds, padding, LayoutDirection::Center)
}

/// Inset layout bounds without losing leading padding when the flow axis runs out of space.
/// Widgets can advance past the viewport; the scissor clips their drawing, not their layout.
fn inset_layout_rect(bounds: UiRect, padding: Padding, dir: LayoutDirection) -> UiRect {
    let [left, right, top, bottom] = padding.as_abs(bounds.width().max(0), bounds.height().max(0));

    enum AxisFlow {
        Forward,
        Reverse,
        Fixed,
    }

    fn inset_axis(min: i32, max: i32, start: i32, end: i32, flow: AxisFlow) -> (i32, i32) {
        match flow {
            AxisFlow::Forward => {
                let leading = min + start.max(0);
                (leading, (max - end).max(leading))
            }
            AxisFlow::Reverse => {
                let leading = max - end.max(0);
                ((min + start).min(leading), leading)
            }
            AxisFlow::Fixed => {
                let leading = (min + start).clamp(min, max);
                (leading, (max - end).max(leading))
            }
        }
    }

    let (x_flow, y_flow) = match dir {
        LayoutDirection::LeftRight(_) => (AxisFlow::Forward, AxisFlow::Fixed),
        LayoutDirection::RightLeft(_) => (AxisFlow::Reverse, AxisFlow::Fixed),
        LayoutDirection::TopDown(_) => (AxisFlow::Fixed, AxisFlow::Forward),
        LayoutDirection::BottomUp(_) => (AxisFlow::Fixed, AxisFlow::Reverse),
        LayoutDirection::Center => (AxisFlow::Fixed, AxisFlow::Fixed),
    };
    let (min_x, max_x) = inset_axis(bounds.min_x, bounds.max_x, left, right, x_flow);
    let (min_y, max_y) = inset_axis(bounds.min_y, bounds.max_y, top, bottom, y_flow);
    UiRect {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

#[derive(Default)]
struct PanelState {
    pub content_width: i32,
    pub content_height: i32,
}

#[derive(Default)]
struct ToggleState {
    offset_x: i32,
}

fn set_bounds_to_width(bounds: &mut UiRect, width: i32, layout_dir: LayoutDirection) {
    let dw = bounds.width() - width;
    match layout_dir {
        LayoutDirection::Center
        | LayoutDirection::TopDown(HorizontalAlignment::Center)
        | LayoutDirection::BottomUp(HorizontalAlignment::Center) => {
            bounds.shrink_x(dw);
        }
        LayoutDirection::LeftRight(_)
        | LayoutDirection::TopDown(HorizontalAlignment::Left)
        | LayoutDirection::BottomUp(HorizontalAlignment::Left) => {
            bounds.max_x -= dw;
        }
        LayoutDirection::RightLeft(_)
        | LayoutDirection::TopDown(HorizontalAlignment::Right)
        | LayoutDirection::BottomUp(HorizontalAlignment::Right) => {
            bounds.min_x += dw;
        }
    }
}

fn set_bounds_to_height(bounds: &mut UiRect, height: i32, layout_dir: LayoutDirection) {
    let dh = bounds.height() - height;
    match layout_dir {
        LayoutDirection::Center
        | LayoutDirection::LeftRight(VerticalAlignment::Center)
        | LayoutDirection::RightLeft(VerticalAlignment::Center) => {
            bounds.shrink_x(dh);
        }
        LayoutDirection::TopDown(_)
        | LayoutDirection::LeftRight(VerticalAlignment::Top)
        | LayoutDirection::RightLeft(VerticalAlignment::Top) => {
            bounds.max_y -= dh;
        }
        LayoutDirection::BottomUp(_)
        | LayoutDirection::LeftRight(VerticalAlignment::Bottom)
        | LayoutDirection::RightLeft(VerticalAlignment::Bottom) => {
            bounds.max_y += dh;
        }
    }
}
