use std::{
    cell::RefCell,
    fs,
    ops::Add,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use std::process::Command;

use color_eyre::{
    eyre::{eyre, OptionExt, WrapErr},
    Result,
};
use log::{error, warn};
use smithay_client_toolkit::{
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            LoopHandle, RegistrationToken,
        },
        client::{
            protocol::{
                wl_output::{Transform, WlOutput},
                wl_surface,
            },
            QueueHandle,
        },
    },
    shell::{
        wlr_layer::{LayerSurface, LayerSurfaceConfigure},
        WaylandSurface,
    },
};

use crate::{
    display_info::DisplayInfo,
    image_loader::ImageLoader,
    image_picker::{ImagePicker, ImageResult},
    render::EglContext,
    wallpaper_groups::WallpaperGroups,
    wallpaper_info::{Sorting, WallpaperInfo},
    wpaperd::Wpaperd,
};

/// Reason for pausing automatic wallpaper cycling
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// Explicit pause via `wpaperctl pause`
    User,
    /// Automatic pause from `wpaperctl set`
    Set,
}

#[derive(Debug)]
pub enum EventSource {
    NotSet,
    /// We need the registration token to remove the timer,
    /// the duration to know how much time this timer is waiting for
    /// and the instant when the image was changed to calculate the remaining
    Running(RegistrationToken, Duration, Instant),
    // The contained value is the duration that was left on the previous timer, used for starting the next timer.
    Paused(Duration),
}

pub struct Surface {
    wl_surface: wl_surface::WlSurface,
    wl_output: WlOutput,
    layer: LayerSurface,
    /// Contains the EGL context and the renderer. The context is None when the previous one became
    /// invalid
    context: Option<EglContext>,
    pub image_picker: ImagePicker,
    event_source: EventSource,
    pub wallpaper_info: WallpaperInfo,
    display_info: DisplayInfo,
    image_loader: Rc<RefCell<ImageLoader>>,
    window_drawn: bool,
    pub loading_image: Option<ImageResult>,
    loading_image_tries: u8,
    /// Determines whether we should skip the next transition. Used to skip
    /// the first transition when starting up.
    ///
    /// See [crate::wallpaper_info::WallpaperInfo]'s `initial_transition` field
    skip_next_transition: bool,
    /// Pause state of the automatic wallpaper sequence.
    /// When Some, only an explicit next/previous wallpaper command will change the wallpaper.
    pause_reason: Option<PauseReason>,
    /// Path to $XDG_STATE_HOME/wpaperd/wallpapers/
    symlink_dir: PathBuf,
    /// A buffer-scale value that must be applied to the wl_surface on the next commit that
    /// follows an eglSwapBuffers call.  Committing a new scale against a stale buffer whose
    /// dimensions are not divisible by the scale triggers Wayland protocol error
    /// invalid_size (error 2 on wl_surface).  We therefore defer the set_buffer_scale call
    /// until draw() has just swapped a fresh buffer at the correct physical dimensions.
    pending_scale: Option<i32>,
}

impl Surface {
    pub fn new(
        wpaperd: &Wpaperd,
        wl_layer: LayerSurface,
        wl_output: WlOutput,
        display_info: DisplayInfo,
        wallpaper_info: WallpaperInfo,
        symlink_dir: PathBuf,
    ) -> Result<Self> {
        let wl_surface = wl_layer.wl_surface().clone();
        // Commit the surface
        wl_surface.commit();

        let image_picker = ImagePicker::new(
            &wallpaper_info,
            &wl_surface,
            wpaperd.filelist_cache.clone(),
            wpaperd.wallpaper_groups.clone(),
        );

        let first_transition = !wallpaper_info.initial_transition;

        let context = match EglContext::new(
            wpaperd.egl_display,
            &wl_surface,
            &wallpaper_info,
            &display_info,
        )
        .wrap_err_with(|| {
            format!(
                "Failed to initialize EGL context for display {}",
                display_info.name
            )
        }) {
            Ok(context) => Some(context),
            Err(err) => {
                error!("{err:?}");
                None
            }
        };

        let mut surface = Self {
            wl_output,
            layer: wl_layer,
            display_info,
            wl_surface,
            context,
            image_picker,
            event_source: EventSource::NotSet,
            wallpaper_info,
            window_drawn: false,
            pause_reason: None,
            image_loader: wpaperd.image_loader.clone(),
            loading_image: None,
            loading_image_tries: 0,
            skip_next_transition: first_transition,
            symlink_dir,
            pending_scale: None,
        };

        // Start loading the wallpaper as soon as possible (i.e. surface creation)
        // It will still be loaded as a texture when we have an openGL context
        if let Err(err) = surface.load_wallpaper() {
            warn!(
                "{:?}",
                err.wrap_err(format!(
                    "Failed to start loading the wallpaper in background for display {}",
                    surface.name()
                ))
            );
        }

        Ok(surface)
    }

    /// Returns true if something has been drawn to the surface
    fn draw(&mut self, qh: &QueueHandle<Wpaperd>) -> Result<()> {
        let loading_image = self.loading_image.is_some();
        let window_drawn = self.window_drawn;
        let adjusted_width = self.display_info.adjusted_width();
        let adjusted_height = self.display_info.adjusted_height();
        let scale_pending = self.pending_scale.is_some();

        // Use the correct context before drawing
        let context = self.get_context()?;
        context
            .make_current()
            .wrap_err("Failed to switch EGL context")?;

        // Check transition status and draw the wallpaper using wall-clock time.
        let transition_running = context.renderer.update_transition_status();
        if transition_running {
            context.draw().wrap_err("Failed to draw the transition")?;
            // Apply a deferred scale change now that we have a fresh buffer.
            if let Some(scale) = self.pending_scale.take() {
                self.wl_surface.set_buffer_scale(scale);
            }
            self.wl_surface
                .damage_buffer(0, 0, adjusted_width, adjusted_height);
            self.queue_draw(qh);
            return Ok(());
        }

        // Skip redrawing while waiting for a new image to load, unless a scale
        // change is pending.  If pending_scale is set we must render a fresh
        // buffer at the new physical dimensions before committing the new scale
        // factor; committing the stale buffer would trigger Wayland protocol
        // error invalid_size (wl_surface error 2).
        if loading_image && window_drawn && !scale_pending {
            self.queue_draw(qh);
            return Ok(());
        }

        context.draw().wrap_err("Failed to draw the wallpaper")?;

        // Apply a deferred scale change now that we have a fresh buffer.
        if let Some(scale) = self.pending_scale.take() {
            self.wl_surface.set_buffer_scale(scale);
        }

        // Mark the entire surface as damaged and commit
        self.wl_surface
            .damage_buffer(0, 0, adjusted_width, adjusted_height);
        self.wl_surface.commit();

        self.window_drawn = true;

        Ok(())
    }

    pub fn try_drawing(&mut self, qh: &QueueHandle<Wpaperd>) {
        match self.draw(qh) {
            Ok(_) => {}
            Err(err) => {
                error!(
                    "{:?}",
                    err.wrap_err(format!(
                        "Failed to draw on display {}",
                        self.display_info.name
                    ))
                );
                // The draw failed for some reason. Invalid the context and try to draw in the next
                // frame
                self.context = None;
                self.wl_surface.frame(qh, self.wl_surface.clone());
            }
        }
    }

    // Start loading a wallpaper with the image_loader.
    // Returns true when it is loaded, false when we need to wait
    // Call surface::frame when this return false
    pub fn load_wallpaper(&mut self) -> Result<bool> {
        // If we were not already trying to load an image
        if self.loading_image.is_none() {
            if let Some(item) = self.image_picker.get_image_from_path(
                &self.wallpaper_info.path,
                &self.wallpaper_info.recursive.clone(),
            ) {
                if self.image_picker.current_image() == *item.path()
                    && !self.image_picker.is_reloading()
                {
                    self.image_picker.clear_first_action();
                    return Ok(true);
                }
                self.loading_image = Some(item);
                if self.get_context()?.renderer.transition_running() {
                    // A new image is ready, load it and end the current transition abruptly
                    self.get_context()?.renderer.transition_finished();
                }
            } else {
                self.image_picker.clear_first_action();
                // we don't need to load any image
                return Ok(true);
            }
        }

        let loading = self
            .loading_image
            .as_ref()
            .expect("loading image to be set")
            .clone();
        let image_path = loading.path().to_path_buf();

        let res = self
            .image_loader
            .borrow_mut()
            .background_load(image_path.clone(), self.name().to_owned());
        match res {
            crate::image_loader::ImageLoaderStatus::Loaded(data) => {
                // Exec Script on wallpaper change
                if self.wallpaper_info.exec.is_some() {
                    self.run_exec_script(&self.wallpaper_info, image_path.clone());
                }

                let background_mode = self.wallpaper_info.mode;
                let offset = self.wallpaper_info.offset;
                self.context
                    .as_mut()
                    .ok_or_else(|| eyre!("EGL context is not available"))?
                    .load_wallpaper(data.into(), background_mode, offset, &self.display_info)?;

                if self.image_picker.is_reloading() {
                    self.image_picker.reloaded();
                } else {
                    self.setup_drawing_image(loading);
                }
                // Restart the counter
                self.loading_image_tries = 0;
                self.loading_image = None;
                Ok(true)
            }
            crate::image_loader::ImageLoaderStatus::Waiting => {
                // wait until the image has been loaded
                Ok(false)
            }
            crate::image_loader::ImageLoaderStatus::Error => {
                // We don't want to try too many times
                self.loading_image_tries += 1;
                // The image we were trying to load failed
                self.loading_image = None;
                // If we have tried too many times, stop
                if self.loading_image_tries != 5 {
                    return self.load_wallpaper();
                }
                Ok(false)
            }
        }
    }

    // Execute bash script function.
    // Provides bash script with name of display and path to wallpaper as arguments
    pub fn run_exec_script(&self, wallpaper_info: &WallpaperInfo, image_path: PathBuf) {
        if let Some(exec_path) = &wallpaper_info.exec {
            let exec_path = exec_path.clone();
            let name = self.name().to_owned();
            let image_path_str = image_path.to_string_lossy().to_string();
            let args = vec![name, image_path_str];
            rayon::spawn(move || {
                match Command::new(exec_path).args(&args).status() {
                    Ok(status) if status.success() => {
                        // Script executed successfully.
                    }
                    Ok(status) => {
                        error!("Script exited with non-zero status: {status}");
                    }
                    Err(err) => {
                        error!("Failed to execute script: {err:?}");
                    }
                }
            });
        }
    }

    pub fn setup_drawing_image(&mut self, result: ImageResult) {
        let transition_time = if self.skip_next_transition {
            self.skip_next_transition = false;
            0
        } else {
            self.wallpaper_info.transition_time
        };

        self.update_wallpaper_link(result.path());
        self.image_picker.update_current_image(result);
        if let Ok(context) = self.get_context() {
            context.renderer.start_transition(transition_time);
        }
        // Update the instant where we have drawn the image
        if let EventSource::Running(registration_token, duration, _) = self.event_source {
            self.event_source = EventSource::Running(registration_token, duration, Instant::now());
        }
    }

    pub fn name(&self) -> &str {
        &self.display_info.name
    }

    pub fn description(&self) -> &str {
        &self.display_info.description
    }

    /// Resize the surface
    pub fn resize(&mut self, qh: &QueueHandle<Wpaperd>) -> Result<()> {
        // self.layer.set_size(width as u32, height as u32);
        self.context
            .as_mut()
            .ok_or_else(|| eyre!("EGL context is not available"))?
            .resize(&self.display_info)
            .wrap_err("Failed to resize EGL window")?;

        // Queue drawing for the next frame. We can directly draw here, but we would still
        // need to queue the draw for the next frame, otherwise wpaperd doesn't work at startup
        self.queue_draw(qh);

        Ok(())
    }

    pub fn change_size(&mut self, configure: LayerSurfaceConfigure, qh: &QueueHandle<Wpaperd>) {
        if self.display_info.change_size(configure) {
            if let Err(err) = self
                .resize(qh)
                .wrap_err_with(|| {
                    format!("Failed to resize the surface for display {}", self.name())
                })
                .and_then(|_| {
                    self.context
                        .as_mut()
                        .ok_or_else(|| eyre!("EGL context is not available"))?
                        .renderer
                        .set_mode(
                            self.wallpaper_info.mode,
                            self.wallpaper_info.offset,
                            &self.display_info,
                        )
                        .wrap_err("Failed to change wallpaper mode")
                })
            {
                error!("{err:?}");
            }
        }
    }

    pub fn change_transform(&mut self, transform: Transform, qh: &QueueHandle<Wpaperd>) {
        if self.display_info.change_transform(transform) {
            self.wl_surface.set_buffer_transform(transform);
            if let Err(err) = self
                .resize(qh)
                .wrap_err("Failed to resize the surface")
                .and_then(|_| {
                    self.context
                        .as_mut()
                        .ok_or_else(|| eyre!("EGL context is not available"))?
                        .renderer
                        .set_mode(
                            self.wallpaper_info.mode,
                            self.wallpaper_info.offset,
                            &self.display_info,
                        )
                        .wrap_err("Failed to change wallpaper mode")
                })
                .and_then(|_| unsafe {
                    self.context
                        .as_mut()
                        .ok_or_else(|| eyre!("EGL context is not available"))?
                        .renderer
                        .set_projection_matrix(transform)
                        .wrap_err("Failed to change wallpaper mode")
                })
                .wrap_err_with(|| format!("Failed to change transform for display {}", self.name()))
            {
                error!("{err:?}");
            }
        }
    }

    pub fn change_scale_factor(&mut self, scale_factor: i32, qh: &QueueHandle<Wpaperd>) {
        if self.display_info.change_scale_factor(scale_factor) {
            // Defer set_buffer_scale until draw() has produced a fresh buffer at the new
            // physical size.  Calling set_buffer_scale and then committing before
            // eglSwapBuffers would apply the new scale to the old (stale) buffer, whose
            // dimensions may not be divisible by the scale, triggering Wayland protocol
            // error invalid_size (wl_surface error 2).
            self.pending_scale = Some(scale_factor);
            // Resize the gl viewport
            if let Err(err) = self.resize(qh).wrap_err_with(|| {
                format!("Failed to resize the surface for display {}", self.name())
            }) {
                error!("{err:?}");
            }
        }
    }

    /// Check that the dimensions are valid
    pub fn is_configured(&self) -> bool {
        self.display_info.is_configured()
    }

    pub fn has_been_drawn(&self) -> bool {
        self.window_drawn
    }

    /// Update the wallpaper_info of this Surface
    /// return true if the duration has changed
    pub fn update_wallpaper_info(
        &mut self,
        handle: &LoopHandle<Wpaperd>,
        qh: &QueueHandle<Wpaperd>,
        mut wallpaper_info: WallpaperInfo,
        wallpaper_groups: Rc<RefCell<WallpaperGroups>>,
    ) {
        if self.wallpaper_info == wallpaper_info {
            return;
        }

        // Put the new value in place
        std::mem::swap(&mut self.wallpaper_info, &mut wallpaper_info);
        let path_changed = needs_new_image(&wallpaper_info, &self.wallpaper_info);
        self.image_picker.update_sorting(
            &self.wallpaper_info,
            &self.wl_surface,
            path_changed,
            &wallpaper_groups,
        );
        if path_changed {
            // ask the image_picker to pick a new a image
            self.image_picker.next_image();
            self.load_new_wallpaper();
        } else if let Some(Sorting::GroupedRandom { .. }) = self.wallpaper_info.sorting {
            // Always queue draw to load changes (needed for GroupedRandom)
            self.queue_draw(qh);
        }
        self.handle_new_duration(&wallpaper_info, handle, path_changed);

        if self.wallpaper_info.mode != wallpaper_info.mode
            || self.wallpaper_info.offset != wallpaper_info.offset
        {
            if let Some(context) = self.context.as_mut() {
                if let Err(err) = context
                    .make_current()
                    .and_then(|_| {
                        context.renderer.set_mode(
                            self.wallpaper_info.mode,
                            self.wallpaper_info.offset,
                            &self.display_info,
                        )
                    })
                    .wrap_err_with(|| {
                        format!(
                            "Failed to change wallpaper mode for display {}",
                            self.name()
                        )
                    })
                {
                    error!("{err:?}");
                }
            }
            if !path_changed {
                // We should draw immediately
                self.try_drawing(qh);
            }
        }
        if self.wallpaper_info.transition != wallpaper_info.transition {
            if let Some(context) = self.context.as_mut() {
                let name = self.display_info.name.clone();
                if let Err(err) = context
                    .make_current()
                    .wrap_err_with(|| format!("Failed to switch EGL context for display {name}"))
                {
                    error!("{err:?}");
                } else {
                    context.renderer.update_transition(
                        self.wallpaper_info.transition.clone(),
                        self.display_info.transform,
                    );
                }
            }
        }
        if self.wallpaper_info.drawn_images_queue_size != wallpaper_info.drawn_images_queue_size {
            self.image_picker
                .update_queue_size(self.wallpaper_info.drawn_images_queue_size);
        }
        if self.wallpaper_info.transition_time != wallpaper_info.transition_time {
            let transition_time = self.wallpaper_info.transition_time;
            if let Ok(context) = self.get_context() {
                context.renderer.update_transition_time(transition_time);
            }
        }
    }

    fn handle_new_duration(
        &mut self,
        wallpaper_info: &WallpaperInfo,
        handle: &LoopHandle<Wpaperd>,
        path_changed: bool,
    ) {
        if self.wallpaper_info.duration != wallpaper_info.duration {
            match (self.wallpaper_info.duration, wallpaper_info.duration) {
                (None, None) => {
                    unreachable!()
                }
                // There was a duration before but now it has been removed
                (None, Some(_)) => {
                    if let EventSource::Running(registration_token, _, _) = self.event_source {
                        handle.remove(registration_token);
                    }
                    self.event_source = EventSource::NotSet;
                }
                // There wasn't a duration before but now it has been added or it has changed
                (Some(new_duration), Some(old_duration)) => {
                    let duration = if !path_changed {
                        // The image drawn is still the same, calculate the time
                        // it was on screen without the timer being paused
                        let time_passed = match self.event_source {
                            EventSource::Running(_, duration, instant) => {
                                // The old_duration is the full duration that the wallpaper needed
                                // to be displayed. The duration is the one that the timer is set
                                // to, which might be different than old_duration if the timer was
                                // paused. So calculate how much time the image was displayed with
                                // this information.
                                old_duration.saturating_sub(duration) + instant.elapsed()
                            }
                            EventSource::Paused(duration) => old_duration - duration,
                            EventSource::NotSet => unreachable!(),
                        };

                        let saturating_sub = new_duration.saturating_sub(time_passed);
                        if saturating_sub.is_zero() {
                            // The image was on screen for the same time as the new duration
                            self.image_picker.next_image();
                            if let Err(err) = self.load_wallpaper().wrap_err_with(|| {
                                format!(
                                    "Failed to query the image loader for display {}",
                                    self.name()
                                )
                            }) {
                                warn!("{err:?}");
                            }
                            new_duration
                        } else {
                            saturating_sub
                        }
                    } else {
                        // the path_changed, we drew a new image, restart the timer
                        new_duration
                    };
                    match self.event_source {
                        EventSource::Running(registration_token, _, _) => {
                            // Remove the previous timer and add a new one
                            handle.remove(registration_token);
                            self.event_source = EventSource::NotSet;
                            self.add_timer(handle, Some(duration));
                        }
                        EventSource::Paused(_) => {
                            // Add a new paused timer
                            self.event_source = EventSource::Paused(duration);
                        }
                        EventSource::NotSet => unreachable!(),
                    }
                }
                _ => {
                    self.add_timer(
                        handle, // The new duration will be picked by add_timer
                        None,
                    );
                }
            }
        }
    }

    /// Add a new timer in the event_loop for the current duration
    /// Stop if there is already a timer added
    pub fn add_timer(&mut self, handle: &LoopHandle<Wpaperd>, duration_left: Option<Duration>) {
        // Timer is already running
        if matches!(self.event_source, EventSource::Running(_, _, _)) {
            return;
        }
        // We need a duration to set a timer
        let duration = match duration_left {
            Some(duration) => Some(duration),
            // Add the transition time to have more precise duration
            None => self.wallpaper_info.duration.map(|d| {
                d.add(Duration::from_millis(
                    self.wallpaper_info.transition_time.into(),
                ))
            }),
        };
        let Some(duration) = duration else { return };

        let timer = Timer::from_duration(duration);

        let name = self.name().to_owned();
        let registration_token = handle
            .insert_source(
                timer,
                move |_deadline, _: &mut (), wpaperd: &mut Wpaperd| {
                    let surface = match wpaperd.surface_from_name(&name).ok_or_eyre({
                        format!("Surface for display {name} is not available in wpaperd registry")
                    }) {
                        Ok(surface) => surface,
                        Err(err) => {
                            error!("{err:?}");
                            return TimeoutAction::Drop;
                        }
                    };

                    // get duration from self.event_source
                    match surface.event_source {
                        EventSource::Running(_, _, _)
                            if surface.wallpaper_info.duration.is_none() =>
                        {
                            TimeoutAction::Drop
                        }
                        EventSource::Running(registration_token, duration, instant) => {
                            // The timer went off before the actual duration expired, run the next
                            // one with the remaining duration
                            let duration = if let Some(duration_left) =
                                remaining_duration(duration, instant)
                            {
                                duration_left
                            } else {
                                // otherwise get the next image and set the new duration
                                // before doing so, we need to check that the transition ended
                                // if it didn't, it means that the transition never ran.
                                // It happens when there is a display with a fullscreen window
                                // and wpaperd surface doesn't receive any frame event.
                                if let Ok(context) = &mut surface.get_context() {
                                    if context.renderer.transition_running() {
                                        // Mark the transition ended, so that we have simulated the
                                        // entire drawing of an image
                                        // This actually never gets called if the draw function can end
                                        // the transition itself. Still, this might be triggered with
                                        // other compositors, left as a safety measure.
                                        context.renderer.transition_finished();
                                    }
                                }
                                surface.image_picker.next_image();
                                surface.load_new_wallpaper();
                                surface.wallpaper_info.duration.unwrap()
                            };
                            surface.event_source =
                                EventSource::Running(registration_token, duration, Instant::now());
                            TimeoutAction::ToDuration(duration)
                        }
                        EventSource::NotSet => TimeoutAction::Drop,
                        _ => unreachable!("timer must be running"),
                    }
                },
            )
            .expect("Failed to insert event source!");

        self.event_source = EventSource::Running(registration_token, duration, Instant::now());
    }

    /// Handle updating the timer based on the pause state of the automatic wallpaper sequence.
    /// Remove the timer if pausing, and add a new timer with the remaining duration of the old
    /// timer when resuming.
    pub fn handle_pause_state(&mut self, handle: &LoopHandle<Wpaperd>) {
        match (self.pause_reason.is_some(), &self.event_source) {
            // Should pause, but timer is still currently running
            (true, EventSource::Running(registration_token, duration, instant)) => {
                // remaining_duration returns None when the timer already expired (elapsed >=
                // duration). This can happen if the timer fires exactly as pause is triggered.
                // Use Duration::ZERO so the next wallpaper loads immediately on resume.
                let remaining = remaining_duration(*duration, *instant).unwrap_or(Duration::ZERO);

                handle.remove(*registration_token);
                self.event_source = EventSource::Paused(remaining);
            }
            // Should resume, but timer is not currently running
            (false, EventSource::Paused(duration)) => {
                self.add_timer(handle, Some(*duration));
            }
            // Otherwise no update is necessary
            (_, _) => {}
        }
    }

    #[inline]
    pub fn queue_draw(&mut self, qh: &QueueHandle<Wpaperd>) {
        self.wl_surface.frame(qh, self.wl_surface.clone());
        self.wl_surface.commit();
    }

    #[inline]
    pub fn load_new_wallpaper(&mut self) {
        if let Err(err) = self.load_wallpaper().wrap_err_with(|| {
            format!(
                "Failed to query the image loader for display {}",
                self.name()
            )
        }) {
            warn!("{err:?}");
        }
    }

    /// Indicate to the main event loop that the automatic wallpaper sequence for this [`Surface`]
    /// should be paused (explicit user request).
    /// The actual pausing/resuming is handled in [`Surface::handle_pause_state`]
    #[inline]
    pub fn pause(&mut self) {
        self.pause_reason = Some(PauseReason::User);
    }

    /// Pause cycling due to `wpaperctl set` - will be auto-resumed by next/previous.
    /// Does NOT override an explicit user pause (PauseReason::User).
    /// The actual pausing/resuming is handled in [`Surface::handle_pause_state`]
    #[inline]
    pub fn pause_for_set(&mut self) {
        if self.pause_reason.is_none() {
            self.pause_reason = Some(PauseReason::Set);
        }
    }

    /// Indicate to the main event loop that the automatic wallpaper sequence for this [`Surface`]
    /// should be resumed.
    /// The actual pausing/resuming is handled in [`Surface::handle_pause_state`]
    #[inline]
    pub fn resume(&mut self) {
        self.pause_reason = None;
    }

    /// Toggle the pause state for this [`Surface`], which is responsible for indicating to the main
    /// event loop that the automatic wallpaper sequence should be paused.
    /// The actual pausing/resuming is handled in [`Surface::handle_pause_state`]
    #[inline]
    pub fn toggle_pause(&mut self) {
        if self.should_pause() {
            self.resume();
        } else {
            self.pause();
        };
    }

    /// Returns a boolean representing whether this [`Surface`] is set to indicate to the main event
    /// loop that its automatic wallpaper sequence should be paused.
    #[inline]
    pub fn should_pause(&self) -> bool {
        self.pause_reason.is_some()
    }

    /// Returns the reason for pausing, if any.
    #[inline]
    pub fn pause_reason(&self) -> Option<PauseReason> {
        self.pause_reason
    }

    pub fn wl_surface(&self) -> &wl_surface::WlSurface {
        &self.wl_surface
    }

    pub fn wl_output(&self) -> &WlOutput {
        &self.wl_output
    }

    pub fn layer(&self) -> &LayerSurface {
        &self.layer
    }

    pub fn status(&self) -> &'static str {
        if self.wallpaper_info.path.is_dir() {
            if self.pause_reason.is_some() {
                "paused"
            } else {
                "running"
            }
        } else {
            "static"
        }
    }

    pub fn get_remaining_duration(&self) -> Option<Duration> {
        match &self.event_source {
            EventSource::Running(_, duration, instant) => remaining_duration(*duration, *instant),
            EventSource::Paused(duration) => Some(*duration),
            EventSource::NotSet => None,
        }
    }

    /// Compute the symlink path for the current wallpaper link.
    ///
    /// If `symlink` is set, `%PORT%` and `%NAME%` are expanded with the display's port name and
    /// description respectively. Relative paths are placed under the XDG state directory /
    /// wallpapers; absolute paths are used as-is. Without `symlink`, the port name is used as the
    /// symlink name under the XDG state directory (previous default behaviour).
    fn wallpaper_link_path(&self) -> PathBuf {
        match &self.wallpaper_info.symlink {
            Some(p) => {
                let expanded = p
                    .to_string_lossy()
                    .replace("%PORT%", self.name())
                    .replace("%NAME%", self.description());
                let expanded = PathBuf::from(expanded);
                if expanded.is_absolute() {
                    expanded
                } else {
                    self.symlink_dir.join(expanded)
                }
            }
            None => self.symlink_dir.join(self.name()),
        }
    }

    /// Add a symlink into .local/state that points to the current wallpaper
    fn update_wallpaper_link(&self, image_path: &Path) {
        let link = self.wallpaper_link_path();

        // remove the previous file if it exists, otherwise symlink() fails. If
        // no file exists, remove_file will return an error of kind NotFound and
        // in that case we ignore the error.
        if let Err(err) = fs::remove_file(&link) {
            if err.kind() != std::io::ErrorKind::NotFound {
                let err = eyre!(err).wrap_err(format!("Failed to remove symlink {link:?}"));
                warn!("{err:?}");
                // Do no try to create a new symlink
                return;
            }
        }

        if let Err(err) = std::os::unix::fs::symlink(image_path, &link)
            .wrap_err_with(|| format!("Failed to create symlink {link:?} to {image_path:?}"))
        {
            warn!("{err:?}");
        }
    }

    /// Check if the context is valid, and try to recreate it if needed
    #[inline]
    pub fn check_context(&mut self, egl_display: egl::Display, qh: &QueueHandle<Wpaperd>) {
        // The context is still valid
        if self.context.is_some() {
            return;
        }

        match EglContext::new(
            egl_display,
            &self.wl_surface,
            &self.wallpaper_info,
            &self.display_info,
        ) {
            Ok(context) => {
                // Assign the new context BEFORE calling load_wallpaper or try_drawing.
                // Both need self.context to be Some: load_wallpaper uploads the decoded
                // image to the GL texture, and try_drawing calls get_context() which
                // returns Err when self.context is None.  Assigning after would cause
                // the decoded image to be silently discarded (consumed from the cache
                // but never uploaded), forcing an unnecessary re-decode from disk.
                self.context = Some(context);
                // Tell the image picker that we are not choosing a new image
                self.image_picker.reload();
                // Ask the background loader to load the image into the new GL context
                let res = self.load_wallpaper();
                match res {
                    Ok(loaded) if loaded => {
                        self.try_drawing(qh);
                    }
                    Ok(_) => {
                        self.wl_surface.frame(qh, self.wl_surface.clone());
                    }
                    Err(err) => {
                        self.wl_surface.frame(qh, self.wl_surface.clone());
                        warn!("{err:?}");
                    }
                }
            }
            Err(err) => {
                error!("{err:?}");
                self.wl_surface.frame(qh, self.wl_surface.clone());
            }
        }
    }

    pub fn get_context(&mut self) -> Result<&mut EglContext> {
        self.context
            .as_mut()
            .ok_or_else(|| eyre!("EGL context is not available"))
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // Do not leave any symlink when a surface gets destroyed.
        // Use remove_file directly rather than checking link.exists() first:
        // exists() follows symlinks and returns false for dangling symlinks
        // (whose target was deleted), which would leave orphaned symlink files
        // on disk.  Mirroring the pattern in update_wallpaper_link, we call
        // remove_file unconditionally and only warn on unexpected errors.
        let link = self.wallpaper_link_path();
        if let Err(err) = fs::remove_file(&link) {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "{:?}",
                    eyre!(err).wrap_err(format!("Failed to remove symlink {link:?}"))
                );
            }
        }
    }
}

fn remaining_duration(duration: Duration, image_changed: Instant) -> Option<Duration> {
    let diff = image_changed.elapsed();

    // only use seconds, we don't need to be precise
    let duration = Duration::from_secs(duration.as_secs());
    let diff = Duration::from_secs(diff.as_secs());

    if duration.saturating_sub(diff).is_zero() {
        None
    } else {
        Some(duration - diff)
    }
}

/// Return true if switching from `old` to `new` requires picking a new image: the path changed
/// and the new path is not a directory containing the old one, or the recursive mode of the
/// directory changed.
fn needs_new_image(old: &WallpaperInfo, new: &WallpaperInfo) -> bool {
    let path_changed =
        old.path != new.path && (!new.path.is_dir() || !old.path.starts_with(&new.path));
    let recursive_changed =
        new.path.is_dir() && old.recursive.unwrap_or_default() != new.recursive.unwrap_or_default();

    path_changed || recursive_changed
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::needs_new_image;
    use crate::wallpaper_info::{Recursive, WallpaperInfo};

    fn info(path: PathBuf, recursive: Option<Recursive>) -> WallpaperInfo {
        WallpaperInfo {
            path,
            recursive,
            ..Default::default()
        }
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wpaperd-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.png"), b"").unwrap();
        std::fs::write(dir.join("b.png"), b"").unwrap();
        dir
    }

    #[test]
    fn same_path_does_not_need_new_image() {
        let dir = test_dir("same");
        assert!(!needs_new_image(&info(dir.clone(), None), &info(dir, None)));
    }

    #[test]
    fn different_file_needs_new_image() {
        let dir = test_dir("file");
        assert!(needs_new_image(
            &info(dir.join("a.png"), None),
            &info(dir.join("b.png"), None),
        ));
    }

    #[test]
    fn different_directory_needs_new_image() {
        let dir = test_dir("dir");
        std::fs::create_dir_all(dir.join("sub2")).unwrap();
        assert!(needs_new_image(
            &info(dir.join("sub"), None),
            &info(dir.join("sub2"), None),
        ));
    }

    #[test]
    fn parent_directory_keeps_current_image() {
        let dir = test_dir("parent");
        assert!(!needs_new_image(
            &info(dir.join("a.png"), None),
            &info(dir.clone(), None),
        ));
    }

    #[test]
    fn recursive_change_needs_new_image() {
        let dir = test_dir("recursive");
        assert!(needs_new_image(
            &info(dir.clone(), Some(Recursive::On)),
            &info(dir, Some(Recursive::Off)),
        ));
    }
}
