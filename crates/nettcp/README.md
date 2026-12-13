# nettcp

A client-only IPv4 stack without I/O: TCP, ARP, DHCP, DNS and ping replies. The caller passes
frames and the time.

**Not here:** the radio, timers and wakers (`firmware/netrun`), TLS (`tlsrec`), listening
sockets, IPv6.

**Layer:** engine, no dependencies. Used by `firmware/netrun`. Why: [own
stack](../../docs/decisions/own-network-stack.md),
[window](../../docs/decisions/receive-window.md).
