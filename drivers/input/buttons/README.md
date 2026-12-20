# buttons

Push buttons and a rotary encoder as pure state machines: debounce, edges with the time of the
edge, short and long presses, a power-off hold on one button, a button held at start ignored;
an encoder's detents from its two contacts (a step counts at rest, after half a cycle).

**Not here:** pins and their interrupts, what a key or a detent does.

**Layer:** drivers (`drivers/input`), no HAL; used by the firmware's board runtime.
