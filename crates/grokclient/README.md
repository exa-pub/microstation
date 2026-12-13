# grokclient

The Grok service client: sign-in and tokens, Connect RPC over its own HTTP/1.1, chats and the
transcript watch, the bot's computer channel, skills.

**Not here:** voice (`grokvoice`), message types (`grokpb`), sockets and TLS (a `Connector`
trait), UI state (`convo`).

**Layer:** protocol. Uses `grokpb`; used by `convo`, `station`, `firmware`, `tools/grokctl`.
Tested against `tools/fakegrok`.
