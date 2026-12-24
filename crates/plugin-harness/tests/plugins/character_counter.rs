use phoenix_runtime::Decoration;
use plugin_harness::scenario;

scenario!(draws_the_count_as_used_over_limit, |app| {
   let drawn = app.decorations(Decoration::ComposerCount, 2000 << 32 | 0x7c);

   assert_eq!(
      drawn.iter().map(phoenix_runtime::Rendered::text).collect::<Vec<_>>(),
      ["124/2000"]
   );
});
