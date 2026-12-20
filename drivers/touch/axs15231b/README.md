# axs15231b

The touch side of the AXS15231B display controller over I2C: the read command and one point.

**Not here:** the display side ([dcs-qspi](../../display/dcs-qspi/README.md)), the INT pin and
its polling, the transform ([touchpoints](../touchpoints/README.md)).

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[part.<id>]` `chip` (`axs15231b`), `addr` (0x3B), `int`, `reset` (shared with
the panel on the Waveshare boards); in `[input]` the transform (Waveshare 3.49: X mirrored,
then swapped, per xiaozhi).
