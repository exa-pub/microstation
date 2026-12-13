# shell

The bot's computer: an emulated POSIX-like shell (parser, interpreter, builtins, regex) and the
session that runs its commands and file requests on a `vfs::Vfs`.

**Not here:** the file systems (`vfs`); the computer channel's protocol (`grokclient`); what
commands reach on the device (the `ShellEnv` that `station` implements).

**Layer:** engine. Uses `vfs`; used by `appsvc` and `station`. `rom/README.md` is shipped to the
device as `/README.md`.
