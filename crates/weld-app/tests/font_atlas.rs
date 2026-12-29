use bevy::{
    prelude::{Assets, Image, Text, TextFont},
    text::{FontAtlasSet, TextLayoutInfo},
};
use weld_app::benchmark::production_app;

#[test]
fn recreating_titles_after_idle_frames_reuses_system_font_textures() {
    let mut app = production_app();
    app.finish();
    app.cleanup();

    let mut first = None;
    for _ in 0..4 {
        let title = app
            .world_mut()
            .spawn((
                Text::new("Window title"),
                TextFont::from_font_size(14.).with_family("monospace"),
            ))
            .id();
        app.update();
        let world = app.world();
        let layout = world.get::<TextLayoutInfo>(title).expect("title layout");
        let texture = layout
            .glyphs
            .first()
            .expect("rendered glyph")
            .atlas_info
            .texture;
        let bytes = world
            .resource::<FontAtlasSet>()
            .total_bytes(world.resource::<Assets<Image>>());
        assert!(bytes > 0);
        assert_eq!(*first.get_or_insert((texture, bytes)), (texture, bytes));

        app.world_mut().despawn(title);
        // Let Bevy evict unused font sources before recreating the tab strip.
        for _ in 0..5 {
            app.update();
        }
    }
}
