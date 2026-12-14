+++
id = "01M9RD4DENQ960Q9QP2QRCCKS2"
title = "Double-clicking goway-setup.exe or goway.exe flashes and closes"
type = "bug"
category = "done"
outcome = "done"
priority = "medium"
reporter = "lognd"
created = "2026-12-13T19:12:34Z"
updated = "2026-12-14T18:29:22Z"

[[acceptance]]
text = "Given a double-clicked binary that owns its console, When run without arguments, Then it says what to do and waits for Enter, and never waits from a shell or pipe"
bound = true
+++

clap prints help and exits.
