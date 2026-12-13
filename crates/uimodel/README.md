# uimodel

The contract between the station and a board's screens: routes, view models, actions, the
screen descriptor and the `Frontend` trait.

**Not here:** drawing (`uikit`), any board's screens (`boards/<id>/ui`), I/O.

**Layer:** frontends (the contract). Uses `uikit` for the values it carries (rectangles,
avatars, QR codes); used by `convo`, `appsvc`, `station`, the boards' UIs and `firmware`.
