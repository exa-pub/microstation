# convo

Conversation controllers: the bots list, chats with live replies, sending, dictation, voice
calls and their tools, avatars.

**Not here:** wire protocols (`grokclient`, `grokvoice`), DSP and the microphone's path
(`audiokit`, `callaudio`), drawing and screens (`uikit`, `boards/<id>/ui`).

**Layer:** feature. Uses `grokclient`, `grokvoice`, `audiokit`, `callaudio` and the `uimodel`
contract; used by `station`. The tests drive the Core2's screens (`ui-touch-rect`).

Inside, the controllers share `ctx` (state, queues, outputs) and `cmds`; `facade` is only the
public API and nothing depends on it.
