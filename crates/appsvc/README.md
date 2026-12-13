# appsvc

The app service: admits WebAssembly apps, gives them the screen, audio, files and HTTP within
their limits, and serves the app shell commands.

**Not here:** the interpreter and its sandbox (`apprt`), the file systems (`vfs`), the shell
(`shell`).

**Layer:** feature. Uses `apprt`, `vfs`, `shell`, the `uimodel` contract and `uikit`'s drawing; used by `station`.
