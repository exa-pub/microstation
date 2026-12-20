# buttons

Two push buttons as a pure state machine: debounce, edges with the time of the edge, short
and long presses, a power-off hold on one of them, a button held at start ignored.

**Not here:** pins and their interrupts, what a key does.

**Layer:** drivers (`drivers/input`), no HAL; used by the firmware's board runtime.
