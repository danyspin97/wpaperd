use std::{path::PathBuf, time::Duration};

use serde::Deserialize;

use crate::render::Transition;

#[derive(Debug, PartialEq, Default, Ord, Eq, PartialOrd, Clone, Copy)]
pub enum Recursive {
    #[default]
    On,
    Off,
}

impl From<bool> for Recursive {
    fn from(b: bool) -> Self {
        if b {
            Recursive::On
        } else {
            Recursive::Off
        }
    }
}

#[derive(PartialEq, Debug)]
pub struct WallpaperInfo {
    pub path: PathBuf,
    pub duration: Option<Duration>,
    pub apply_shadow: bool,
    pub sorting: Option<Sorting>,
    pub mode: BackgroundMode,
    /// The queue size set in the configuration; None means the queue is
    /// automatically sized to the number of available wallpapers
    pub drawn_images_queue_size: Option<usize>,
    pub transition_time: u32,

    /// Determines if we should show the transition between black and first
    /// wallpaper. `false` means we instantly cut to the first wallpaper,
    /// `true` means we fade from black to the first wallpaper.
    pub initial_transition: bool,
    pub transition: Transition,

    /// Determine the offset for the wallpaper to be drawn into the screen
    /// Must be from 0.0 to 1.0, by default is 0.0 in tile mode and 0.5 in all the others
    pub offset: Option<f32>,

    /// Recursively iterate the directory set as path
    pub recursive: Option<Recursive>,
    pub exec: Option<PathBuf>,

    /// Path for a symlink pointing to the current wallpaper.
    /// Relative paths are resolved under $XDG_STATE_HOME/wpaperd/wallpapers/.
    pub symlink: Option<PathBuf>,
}

impl Default for WallpaperInfo {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            duration: None,
            apply_shadow: false,
            sorting: None,
            mode: BackgroundMode::default(),
            drawn_images_queue_size: None,
            transition_time: Transition::Fade {}.default_transition_time(),
            initial_transition: true,
            transition: Transition::Fade {},
            offset: None,
            recursive: None,
            exec: None,
            symlink: None,
        }
    }
}

#[derive(Debug, Copy, Clone, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sorting {
    #[default]
    Random,
    #[serde(skip)]
    GroupedRandom {
        group: u8,
    },
    Ascending,
    Descending,
}

#[derive(Debug, Copy, Clone, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackgroundMode {
    Stretch,
    #[default]
    Center,
    Fit,
    Tile,
    FitBorderColor,
}
