# OSCQuery module

Updated 2026-12-01. **100% verified (4 of 4 module acceptance items).** OSCQuery
mirrors and controls remote nodes through the standard workbench. The broader
app suite from the initial implementation finished with 1,855 passed, 22 failed
and 15 ignored. Its Sound Card output-selection persistence failure also
reproduces in the baseline build.

| Acceptance | State | Evidence |
| --- | --- | --- |
| Discovery and independent endpoints | Accepted | LAN discovery and retirement, advertised WebSocket and UDP ports, manual WebSocket and length-prefixed TCP overrides. |
| Typed mirror, Listen, and exclusions | Accepted | Nested OSC argument types, inbound feedback without echo, subscription overrides, namespace updates and project save/reload with branch restoration. |
| Connection sync and reconnect | Accepted | Remote pull, local push on automatic reconnect, subscription restoration and stable identity. |
| App catalog, commands, and scripts | Accepted | The app created the module through the manager. The test checked its refresh command catalog and script descriptor. Chataigne UI reported zero errors and warnings. |

Each row counts once after its check passes. Chataigne owns network discovery and
the mirrored Golden node tree. The acceptance check uses the app module against
HTTP, WebSocket, and OSC loopback peers. See the [usage guide](../guides/oscquery.md).

The namespace import follow-up started at 17:32 Europe/Paris with an 18:17 cutoff.
All eight focused tests passed with multicast enabled. They cover missing root
paths, server-name wrappers, real namespace prefixes, and the original OSC addresses
used for streaming and writes. The focused run used an isolated checkout at
`6dc86f7d8` with the OSCQuery sources because in-progress DMX code blocked the
shared app build. Strict Clippy passed in the isolated checkout. Formatting
checks passed in Chataigne and Golden Core.
