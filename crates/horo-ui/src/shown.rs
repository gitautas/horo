//! How big each remote camera in a call is on screen, so the call asks the
//! server for no more than that. Tiles say so as they're laid out; a tile
//! that isn't drawn any more (the call is behind another window, or its
//! person off the stage) is forgotten after a while.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use horo_rtc::call::View;

/// How long a tile counts after it was last drawn. A camera's tile is drawn
/// with each of its pictures; this also keeps a resize, or a glance at
/// something else, from switching layers back and forth.
const REMEMBERED: Duration = Duration::from_secs(3);

/// The sizes cameras are sent in, as (width, height).
const LAYERS: [(u32, u32); 3] = [(320, 180), (640, 360), (1280, 720)];

/// A tile's width and height in device pixels, and when it was last drawn so.
type Tile = (u32, u32, Instant);

/// The tiles each camera is drawn in, by identity.
#[derive(Clone, Default)]
pub struct Shown(Arc<Mutex<HashMap<String, Vec<Tile>>>>);

impl Shown {
    /// `identity`'s camera was just laid out in a tile of this size.
    pub fn drawn(&self, identity: &str, width: u32, height: u32, now: Instant) {
        let Ok(mut tiles) = self.0.lock() else { return };
        let sizes = tiles.entry(identity.to_owned()).or_default();
        match sizes.iter_mut().find(|s| (s.0, s.1) == (width, height)) {
            Some(size) => size.2 = now,
            None => sizes.push((width, height, now)),
        }
    }

    /// The view to ask for, for `identity`'s camera: the layer for the
    /// biggest tile it has lately had. The smallest, never none, when it
    /// isn't shown: coming back to the call then has a picture at once.
    pub fn view(&self, identity: &str, now: Instant) -> View {
        let height = self.0.lock().map_or(0, |mut tiles| {
            let Some(sizes) = tiles.get_mut(identity) else { return 0 };
            sizes.retain(|s| now.saturating_duration_since(s.2) < REMEMBERED);
            // A 16:9 picture shown whole in the tile.
            sizes.iter().map(|&(w, h, _)| h.min(w * 9 / 16)).max().unwrap_or(0)
        });
        // Up to a quarter larger than it comes, a picture still looks sharp.
        let (w, h) = LAYERS.into_iter().find(|(_, h)| height <= h * 5 / 4).unwrap_or(LAYERS[2]);
        View::Size(w, h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layer_covers_the_tile() {
        let (shown, now) = (Shown::default(), Instant::now());
        for (tile, layer) in [((352, 198), 180), ((800, 450), 360), ((1200, 675), 720), ((3000, 1700), 720), ((400, 1600), 180)] {
            let who = format!("{tile:?}");
            shown.drawn(&who, tile.0, tile.1, now);
            assert!(matches!(shown.view(&who, now), View::Size(_, h) if h == layer), "{tile:?}: {:?}", shown.view(&who, now));
        }
    }

    #[test]
    fn the_biggest_recent_tile_counts() {
        let (shown, start) = (Shown::default(), Instant::now());
        assert_eq!(shown.view("ann", start), View::Size(320, 180), "never drawn");
        shown.drawn("ann", 1280, 720, start);
        shown.drawn("ann", 352, 198, start + Duration::from_secs(2));
        assert_eq!(shown.view("ann", start + Duration::from_secs(2)), View::Size(1280, 720));
        assert_eq!(shown.view("ann", start + Duration::from_secs(4)), View::Size(320, 180), "the big tile is gone");
        shown.drawn("ann", 1280, 720, start + Duration::from_secs(5));
        assert_eq!(shown.view("ann", start + Duration::from_secs(5)), View::Size(1280, 720), "bigger at once");
    }
}
