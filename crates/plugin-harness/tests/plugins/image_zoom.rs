use phoenix_runtime::ImageLens;
use plugin_harness::{
   Host,
   scenario,
};

const LENS: ImageLens = ImageLens {
   zoom:     2.0,
   size:     100.0,
   speed:    0.5,
   inverted: true,
   square:   false,
   nearest:  false,
};

scenario!(starts_with_a_small_round_lens, |app| {
   assert_eq!(app.lens(), Some(LENS));
});

scenario!(shows_the_pixels_where_the_client_can, |app| {
   app.setting("nearestNeighbour").switch(true);

   assert_eq!(
      app.lens(),
      Some(ImageLens {
         nearest: matches!(app.host(), Host::Windows),
         ..LENS
      })
   );
});

scenario!(keeps_what_the_wheel_left_the_lens_at, |app| {
   app.lens_used(3.5, 250.0);

   assert_eq!(
      app.lens(),
      Some(ImageLens {
         zoom: 3.5,
         size: 250.0,
         ..LENS
      })
   );
});

scenario!(starts_over_each_press_without_save_zoom_values, |app| {
   app.setting("saveZoomValues").switch(false);

   app.lens_used(3.5, 250.0);

   assert_eq!(app.lens(), Some(LENS));
});

scenario!(takes_its_options_from_the_settings, |app| {
   app.setting("invertScroll").switch(false);
   app.setting("square").switch(true);
   app.setting("zoom").number(7.25);
   app.setting("size").number(400.0);
   app.setting("zoomSpeed").number(1.5);

   assert_eq!(
      app.lens(),
      Some(ImageLens {
         zoom: 7.25,
         size: 400.0,
         speed: 1.5,
         inverted: false,
         square: true,
         ..LENS
      })
   );
});

scenario!(clamps_inputs_but_keeps_fine_wheel_values, |app| {
   app.setting("zoom").number(98.0);
   app.setting("size").number(-8.0);
   app.setting("zoomSpeed").number(0.02);
   app.setting("zoom").number(f64::NAN);
   assert_eq!(
      app.lens(),
      Some(ImageLens {
         zoom: 50.0,
         size: 50.0,
         speed: 0.1,
         ..LENS
      })
   );
   app.lens_used(3.1, 247.0);
   assert_eq!(
      app.lens(),
      Some(ImageLens {
         zoom: 3.1,
         size: 247.0,
         speed: 0.1,
         ..LENS
      })
   );
});
