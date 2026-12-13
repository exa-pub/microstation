# Bot avatars

One SVG per `avatar_shape` id: a posed body outline with two eye holes. These avatars are the
official Grok app's artwork, used as is so that the user's bots look the way the app shows them.
They are not covered by this repository's MIT licence; all rights in them are held by their
owner.

`xtask` rasterises them into `src/gen/avatars*.bin`. The fill colour in the files does not
matter: avatars are tinted at draw time.
