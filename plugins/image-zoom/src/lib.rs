use std::cell::RefCell;

use sunbird::plugin::{
   log::{
      Level,
      write,
   },
   settings::{
      Value,
      set,
   },
   ui::{
      ImageLens,
      Mounted,
      add_image_lens,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "saveZoomValues",
      title = "Save Zoom Values",
      description = "Remember the zoom and lens size after each press",
      default = true
   )]
   save:     bool,
   #[setting(
      key = "invertScroll",
      title = "Invert Scroll",
      description = "Scroll up to zoom in or enlarge the lens",
      default = true
   )]
   inverted: bool,
   #[setting(
      key = "nearestNeighbour",
      title = "Nearest Neighbour",
      description = "Show pixels without smoothing (Windows only)",
      default = false
   )]
   nearest:  bool,
   #[setting(
      key = "square",
      title = "Square",
      description = "Make the lens square",
      default = false
   )]
   square:   bool,
   #[setting(
      key = "zoom",
      title = "Zoom",
      description = "Magnification",
      min = 1.0,
      max = 50.0,
      step = 0.25,
      default = 2.0
   )]
   zoom:     f64,
   #[setting(
      key = "size",
      title = "Size",
      description = "Lens width in pixels",
      min = 50.0,
      max = 1000.0,
      step = 10.0,
      default = 100.0
   )]
   size:     f64,
   #[setting(
      key = "zoomSpeed",
      title = "Zoom Speed",
      description = "Change per wheel notch",
      min = 0.1,
      max = 5.0,
      step = 0.1,
      default = 0.5
   )]
   speed:    f64,
}

thread_local! {
   static MOUNTED: RefCell<Option<Mounted>> = const { RefCell::new(None) };
}

fn mount(options: &Options) -> Result<(), String> {
   let lens = |nearest| {
      add_image_lens(0, ImageLens {
         zoom: options.zoom,
         size: options.size,
         speed: options.speed,
         inverted: options.inverted,
         square: options.square,
         nearest,
      })
   };
   let mounted = match lens(options.nearest) {
      Err(_) if options.nearest => lens(false),
      result => result,
   };
   MOUNTED.set(Some(mounted.map_err(|err| err.name().to_owned())?));
   Ok(())
}

struct ImageZoom;

#[sunbird_sdk::plugin(
   platform: ["windows-x86_64", "linux-x86_64"],
   settings: Options,
   grants: [],
   description: "Hold the left mouse button over an image or GIF in the media viewer. Scroll to zoom, or hold Shift and scroll to resize the lens.",
   version: "1.0.0",
   min_sunbird: "2026.12.19.2012",
   author: "Aria",
)]
impl Plugin for ImageZoom {
   async fn init() -> Result<(), String> {
      mount(&Options::load())
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      if let Err(err) = mount(&options) {
         write(Level::Warn, &format!("no lens: {err}"));
      }
   }

   async fn lens_changed(_tag: u32, zoom: f64, size: f64) {
      let options = Options::load();
      if options.save {
         if options.zoom.to_bits() != zoom.to_bits() {
            set("zoom", &Value::Number(zoom));
         }
         if options.size.to_bits() != size.to_bits() {
            set("size", &Value::Number(size));
         }
      }
   }
}
