#![warn(missing_docs)]
#![doc = include_str!("../README.md")]

#[cfg(feature = "internal_bevy_egui")]
mod egui_support;
mod normalized_zoom_inputs;
use bevy::{
    camera::CameraProjection,
    input::{gestures::PinchGesture, mouse::MouseWheel},
    math::{Rect, vec2},
    prelude::*,
    shape::Aabb2d,
    window::PrimaryWindow,
};
use normalized_zoom_inputs::NormalizedZoomInputs;
use std::ops::RangeInclusive;

/// Plugin that adds the necessary systems for `PanCam` components to work
#[derive(Default)]
pub struct PanCamPlugin;

/// System set to allow ordering of `PanCamPlugin`
#[derive(Debug, Clone, Copy, SystemSet, PartialEq, Eq, Hash)]
pub struct PanCamSystems;

/// Trigger this event after changing the camera bounds potentially outside the safe zone.
#[derive(EntityEvent)]
pub struct PanCamClampBounds {
    /// The entity that triggered the event
    pub entity: Entity,
}

/// Which keys move the camera in particular directions for keyboard movement
#[derive(Debug, Clone, PartialEq, Eq, Hash, Reflect)]
pub struct DirectionKeys {
    ///  The keys that move the camera up
    pub up: Vec<KeyCode>,
    ///  The keys that move the camera down
    pub down: Vec<KeyCode>,
    ///  The keys that move the camera left
    pub left: Vec<KeyCode>,
    ///  The keys that move the camera right
    pub right: Vec<KeyCode>,
}

impl DirectionKeys {
    /// No keys move the camera
    pub const NONE: Self = Self {
        up: vec![],
        down: vec![],
        left: vec![],
        right: vec![],
    };

    /// The camera is moved by the arrow keys
    pub fn arrows() -> Self {
        Self {
            up: vec![KeyCode::ArrowUp],
            down: vec![KeyCode::ArrowDown],
            left: vec![KeyCode::ArrowLeft],
            right: vec![KeyCode::ArrowRight],
        }
    }

    /// The camera is moved by the WASD keys
    pub fn wasd() -> Self {
        Self {
            up: vec![KeyCode::KeyW],
            down: vec![KeyCode::KeyS],
            left: vec![KeyCode::KeyA],
            right: vec![KeyCode::KeyD],
        }
    }

    /// The camera is moved by the arrow and WASD keys
    pub fn arrows_and_wasd() -> Self {
        Self {
            up: vec![KeyCode::ArrowUp, KeyCode::KeyW],
            down: vec![KeyCode::ArrowDown, KeyCode::KeyS],
            left: vec![KeyCode::ArrowLeft, KeyCode::KeyA],
            right: vec![KeyCode::ArrowRight, KeyCode::KeyD],
        }
    }

    fn direction(&self, keyboard_buttons: &Res<ButtonInput<KeyCode>>) -> Vec2 {
        let mut direction = Vec2::ZERO;

        if self.left.iter().any(|key| keyboard_buttons.pressed(*key)) {
            direction.x -= 1.;
        }

        if self.right.iter().any(|key| keyboard_buttons.pressed(*key)) {
            direction.x += 1.;
        }

        if self.up.iter().any(|key| keyboard_buttons.pressed(*key)) {
            direction.y += 1.;
        }

        if self.down.iter().any(|key| keyboard_buttons.pressed(*key)) {
            direction.y -= 1.;
        }

        direction
    }
}

impl Plugin for PanCamPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Update,
            (do_camera_movement, do_camera_zoom)
                .chain()
                .in_set(PanCamSystems),
        )
        .add_observer(on_clamp_bounds)
        .register_type::<PanCam>()
        .register_type::<DirectionKeys>();

        #[cfg(feature = "internal_bevy_egui")]
        app.add_plugins(egui_support::EguiPanCamPlugin);
    }
}

fn do_camera_zoom(
    mut query: Query<(&PanCam, &Camera, &mut Projection, &mut Transform)>,
    pinch_events: MessageReader<PinchGesture>,
    scroll_events: MessageReader<MouseWheel>,
    primary_window: Query<&Window, With<PrimaryWindow>>,
) {
    let zoom_inputs = NormalizedZoomInputs::from_events(scroll_events, pinch_events);
    if zoom_inputs.is_empty() {
        return;
    }

    let Ok(window) = primary_window.single() else {
        return;
    };

    for (pan_cam, camera, mut proj, mut transform) in &mut query {
        if !pan_cam.enabled {
            continue;
        }

        let proj = match &mut *proj {
            Projection::Orthographic(proj) => proj,
            _ => continue,
        };

        let view_size = camera.logical_viewport_size().unwrap_or(window.size());

        let prev_scale = proj.scale;
        let zoom_delta = zoom_inputs.apply_sensitivity(
            pan_cam.mouse_wheel_sensitivity,
            pan_cam.pinch_gesture_sensitivity,
        );
        proj.scale *= 1. - zoom_delta;

        constrain_proj_scale(
            proj,
            pan_cam.rect().size(),
            &pan_cam.scale_range(),
            view_size,
        );

        let cursor_normalized_viewport_pos = window
            .cursor_position()
            .map(|cursor_pos| {
                let view_pos = camera
                    .logical_viewport_rect()
                    .map(|v| v.min)
                    .unwrap_or(Vec2::ZERO);

                ((cursor_pos - view_pos) / view_size) * 2. - Vec2::ONE
            })
            .map(|p| vec2(p.x, -p.y));

        // Move the camera position to normalize the projection window
        let (Some(cursor_normalized_view_pos), true) =
            (cursor_normalized_viewport_pos, pan_cam.zoom_to_cursor)
        else {
            continue;
        };

        let proj_size = proj.area.max / prev_scale;

        let cursor_world_pos =
            transform.translation.truncate() + cursor_normalized_view_pos * proj_size * prev_scale;

        let proposed_cam_pos =
            cursor_world_pos - cursor_normalized_view_pos * proj_size * proj.scale;

        // As we zoom out, we don't want the viewport to move beyond the provided
        // boundary. If the most recent change to the camera zoom would move cause
        // parts of the window beyond the boundary to be shown, we need to change the
        // camera position to keep the viewport within bounds.
        transform.translation =
            clamp_to_safe_zone(proposed_cam_pos, pan_cam.aabb(), proj.area.size())
                .extend(transform.translation.z);
    }
}

/// `max_scale_within_bounds` is used to find the maximum safe zoom out/projection
/// scale when we have been provided with minimum and maximum x boundaries for
/// the camera.
fn max_scale_within_bounds(
    bounded_area_size: Vec2,
    proj: &OrthographicProjection,
    window_size: Vec2, //viewport?
) -> Vec2 {
    let mut proj = proj.clone();
    proj.scale = 1.;
    proj.update(window_size.x, window_size.y);
    let base_world_size = proj.area.size();
    bounded_area_size / base_world_size
}

/// Makes sure that the camera projection scale stays in the provided bounds
/// and range.
fn constrain_proj_scale(
    proj: &mut OrthographicProjection,
    bounded_area_size: Vec2,
    scale_range: &RangeInclusive<f32>,
    window_size: Vec2,
) {
    proj.scale = proj.scale.clamp(*scale_range.start(), *scale_range.end());

    // If there is both a min and max boundary, that limits how far we can zoom.
    // Make sure we don't exceed that
    if bounded_area_size.x.is_finite() || bounded_area_size.y.is_finite() {
        let max_safe_scale = max_scale_within_bounds(bounded_area_size, proj, window_size);
        proj.scale = proj.scale.min(max_safe_scale.x).min(max_safe_scale.y);
    }
}

/// Clamps a camera position to a safe zone. "Safe" means that each screen
/// corner is constrained to the corresponding bound corner.
///
/// Since bevy doesn't provide a `shrink` method on a `Rect` yet, we have to
/// operate on `Aabb2d` type.
fn clamp_to_safe_zone(pos: Vec2, aabb: Aabb2d, bounded_area_size: Vec2) -> Vec2 {
    // Shrink the bounds by half the visible area on each side, without calling
    // `Aabb2d::shrink`, which asserts when the result would be inverted.
    let half_area = bounded_area_size / 2.;
    let shrunk_min = aabb.min + half_area;
    let shrunk_max = aabb.max - half_area;

    // When the visible area is larger than the bounds on an axis, shrinking
    // makes min greater than max on that axis, and clamping would panic.
    // Center the camera on the bounds on that axis instead.
    // See https://github.com/johanhelsing/bevy_pancam/issues/73.
    let center = (aabb.min + aabb.max) / 2.;
    let clamp_axis = |value: f32, min: f32, max: f32, center: f32| {
        if min > max {
            center
        } else {
            value.clamp(min, max)
        }
    };

    vec2(
        clamp_axis(pos.x, shrunk_min.x, shrunk_max.x, center.x),
        clamp_axis(pos.y, shrunk_min.y, shrunk_max.y, center.y),
    )
}

fn do_camera_movement(
    primary_window: Query<&Window, With<PrimaryWindow>>,
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    keyboard_buttons: Res<ButtonInput<KeyCode>>,
    mut query: Query<(&PanCam, &Camera, &mut Transform, &Projection)>,
    mut last_pos: Local<Option<Vec2>>,
    time: Res<Time<Real>>,
) {
    let Ok(window) = primary_window.single() else {
        return;
    };
    let window_size = window.size();

    // Use position instead of MouseMotion, otherwise we don't get acceleration
    // movement
    let current_pos = match window.cursor_position() {
        Some(c) => vec2(c.x, -c.y),
        None => return,
    };
    let delta_device_pixels = current_pos - last_pos.unwrap_or(current_pos);

    for (pan_cam, camera, mut transform, projection) in &mut query {
        if !pan_cam.enabled {
            continue;
        }

        let projection = match projection {
            Projection::Orthographic(proj) => proj,
            _ => continue,
        };

        let proj_area_size = projection.area.size();

        let viewport_size = camera.logical_viewport_size().unwrap_or(window_size);
        let world_units_per_pixel = proj_area_size / viewport_size;

        let mouse_delta = if !pan_cam
            .grab_buttons
            .iter()
            .any(|btn| mouse_buttons.pressed(*btn) && !mouse_buttons.just_pressed(*btn))
        {
            Vec2::ZERO
        } else {
            delta_device_pixels * world_units_per_pixel
        };

        let direction = pan_cam.move_keys.direction(&keyboard_buttons);

        let keyboard_delta = time.delta_secs()
            * direction.normalize_or_zero()
            * pan_cam.speed
            * world_units_per_pixel;
        let delta = mouse_delta - keyboard_delta;

        if delta == Vec2::ZERO {
            continue;
        }

        // The proposed new camera position
        let proposed_cam_pos = transform.translation.truncate() - delta;

        transform.translation =
            clamp_to_safe_zone(proposed_cam_pos, pan_cam.aabb(), proj_area_size)
                .extend(transform.translation.z);
    }
    *last_pos = Some(current_pos);
}

fn on_clamp_bounds(
    event: On<PanCamClampBounds>,
    mut query: Query<(&PanCam, &mut Transform, &Projection)>,
) {
    if let Ok((pan_cam, mut transform, Projection::Orthographic(projection))) =
        query.get_mut(event.observer())
    {
        if !pan_cam.enabled {
            return;
        }

        let proj_area_size = projection.area.size();
        let proposed_cam_pos = transform.translation.truncate();

        transform.translation =
            clamp_to_safe_zone(proposed_cam_pos, pan_cam.aabb(), proj_area_size)
                .extend(transform.translation.z);
    } else {
        warn_once!("Tried to clamp bounds for an unsupported entity.");
    }
}

/// A component that adds panning camera controls to an orthographic camera
#[derive(Component, Reflect)]
#[reflect(Component)]
#[require(Camera2d)]
pub struct PanCam {
    /// The mouse buttons that will be used to drag and pan the camera
    pub grab_buttons: Vec<MouseButton>,
    /// The keyboard keys that will be used to move the camera
    pub move_keys: DirectionKeys,
    /// Keyboard movement speed in logical pixels per second.
    ///
    /// Converted to world units using the camera's projected area and viewport
    /// size, so it works correctly with all scaling modes (including `AutoMin`).
    pub speed: f32,
    /// Whether camera currently responds to user input
    pub enabled: bool,
    /// When true, zooming the camera will center on the mouse cursor
    ///
    /// When false, the camera will stay in place, zooming towards the
    /// middle of the screen
    pub zoom_to_cursor: bool,
    /// The minimum scale for the camera
    ///
    /// The orthographic projection's scale will be clamped at this value when
    /// zooming in. Pass `f32::NEG_INFINITY` to disable clamping.
    pub min_scale: f32,
    /// The maximum scale for the camera
    ///
    /// The orthographic projection's scale will be clamped at this value when
    /// zooming out. Pass `f32::INFINITY` to disable clamping.
    pub max_scale: f32,
    /// The minimum x position of the camera window
    ///
    /// The orthographic projection will be clamped to this boundary both when
    /// dragging the window, and zooming out. Pass `f32::NEG_INFINITY` to disable
    /// clamping.
    pub min_x: f32,
    /// The maximum x position of the camera window
    ///
    /// The orthographic projection will be clamped to this boundary both when
    /// dragging the window, and zooming out. Pass `f32::INFINITY` to disable
    /// clamping.
    pub max_x: f32,
    /// The minimum y position of the camera window
    ///
    /// The orthographic projection will be clamped to this boundary both when
    /// dragging the window, and zooming out. Pass `f32::NEG_INFINITY` to disable
    /// clamping.
    pub min_y: f32,
    /// The maximum y position of the camera window
    ///
    /// The orthographic projection will be clamped to this boundary both when
    /// dragging the window, and zooming out. Pass `f32::INFINITY` to disable
    /// clamping.
    pub max_y: f32,
    /// Adjust the zoom sensitivity of [`MouseWheel`] events.
    pub mouse_wheel_sensitivity: f32,
    /// Adjust the zoom sensitivity of [`PinchGesture`] events.
    pub pinch_gesture_sensitivity: f32,
}

impl PanCam {
    /// Returns (min, max) bound tuple
    fn bounds(&self) -> (Vec2, Vec2) {
        let min = vec2(self.min_x, self.min_y);
        let max = vec2(self.max_x, self.max_y);
        (min, max)
    }

    /// Returns the bounding `Rect`
    fn rect(&self) -> Rect {
        let (min, max) = self.bounds();
        Rect { min, max }
    }

    /// Returns the bounding `Aabb2d`
    fn aabb(&self) -> Aabb2d {
        let (min, max) = self.bounds();
        Aabb2d { min, max }
    }

    /// Returns the scale inclusive range
    fn scale_range(&self) -> RangeInclusive<f32> {
        self.min_scale..=self.max_scale
    }
}

impl Default for PanCam {
    fn default() -> Self {
        Self {
            move_keys: DirectionKeys::arrows_and_wasd(),
            speed: 200.,
            grab_buttons: vec![MouseButton::Left, MouseButton::Right, MouseButton::Middle],
            enabled: true,
            zoom_to_cursor: true,
            min_scale: 0.00001,
            max_scale: f32::INFINITY,
            min_x: f32::NEG_INFINITY,
            max_x: f32::INFINITY,
            min_y: f32::NEG_INFINITY,
            max_y: f32::INFINITY,
            mouse_wheel_sensitivity: 1.,
            pinch_gesture_sensitivity: 1.,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::INFINITY;

    use bevy::ecs::schedule::{LogLevel, ScheduleBuildSettings};
    use bevy::prelude::*;

    use super::*;
    use bevy::prelude::OrthographicProjection;

    #[test]
    fn pancam_has_no_execution_order_ambiguities() {
        let mut app = App::new();
        app.add_plugins(PanCamPlugin);
        app.configure_schedules(ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..default()
        });

        let result = app
            .world_mut()
            .schedule_scope(Update, |world, schedule| schedule.initialize(world));

        if let Err(e) = result {
            panic!("PanCamPlugin should not introduce execution order ambiguities: {e}");
        }
    }

    /// Simple mock function to construct a square projection from a window size
    fn mock_proj(window_size: Vec2) -> OrthographicProjection {
        let mut proj = OrthographicProjection::default_2d();
        proj.update(window_size.x, window_size.y);
        proj
    }

    #[test]
    fn bounds_matching_window_width_have_max_scale_1() {
        let window_size = vec2(100., 100.);
        let proj = mock_proj(window_size);
        assert_eq!(
            max_scale_within_bounds(vec2(100., INFINITY), &proj, window_size).x,
            1.
        );
    }

    // boundaries are 1/2 the size of the projection window
    #[test]
    fn bounds_half_of_window_width_have_half_max_scale() {
        let window_size = vec2(100., 100.);
        let proj = mock_proj(window_size);
        assert_eq!(
            max_scale_within_bounds(vec2(50., INFINITY), &proj, window_size).x,
            0.5
        );
    }

    // boundaries are 2x the size of the projection window
    #[test]
    fn bounds_twice_of_window_width_have_max_scale_2() {
        let window_size = vec2(100., 100.);
        let proj = mock_proj(window_size);
        assert_eq!(
            max_scale_within_bounds(vec2(200., INFINITY), &proj, window_size).x,
            2.
        );
    }

    #[test]
    fn bounds_matching_window_height_have_max_scale_1() {
        let window_size = vec2(100., 100.);
        let proj = mock_proj(window_size);
        assert_eq!(
            max_scale_within_bounds(vec2(INFINITY, 100.), &proj, window_size).y,
            1.
        );
    }

    // boundaries are 1/2 the size of the projection window
    #[test]
    fn bounds_half_of_window_height_have_half_max_scale() {
        let window_size = vec2(100., 100.);
        let proj = mock_proj(window_size);
        assert_eq!(
            max_scale_within_bounds(vec2(INFINITY, 50.), &proj, window_size).y,
            0.5
        );
    }

    // boundaries are 2x the size of the projection window
    #[test]
    fn bounds_twice_of_window_height_have_max_scale_2() {
        let window_size = vec2(100., 100.);
        let proj = mock_proj(window_size);
        assert_eq!(
            max_scale_within_bounds(vec2(INFINITY, 200.), &proj, window_size).y,
            2.
        );
    }
}

#[cfg(test)]
mod clamp_tests {
    use super::*;

    #[test]
    fn clamp_centers_camera_when_view_is_larger_than_bounds() {
        // Regression test for https://github.com/johanhelsing/bevy_pancam/issues/73:
        // when the visible area grew larger than the clamped bounds (for example after
        // resizing the window), shrinking the bounds by half the visible size made
        // min greater than max, and Vec2::clamp panicked.

        let bounds = Aabb2d::new(Vec2::ZERO, vec2(100., 50.));

        let clamped = clamp_to_safe_zone(vec2(10., -5.), bounds, vec2(300., 200.));

        assert_eq!(clamped, Vec2::ZERO);
    }

    #[test]
    fn clamp_centers_only_the_axis_where_view_is_larger_than_bounds() {
        let bounds = Aabb2d::new(Vec2::ZERO, vec2(100., 50.));

        // Wider than the bounds on x, but still inside them on y.
        let clamped = clamp_to_safe_zone(vec2(10., 40.), bounds, vec2(300., 50.));

        assert_eq!(clamped, vec2(0., 25.));
    }

    #[test]
    fn clamp_still_keeps_camera_inside_bounds_when_view_fits() {
        let bounds = Aabb2d::new(Vec2::ZERO, vec2(100., 50.));

        let clamped = clamp_to_safe_zone(vec2(1000., -1000.), bounds, vec2(100., 50.));

        assert_eq!(clamped, vec2(50., -25.));
    }
}
