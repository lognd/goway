+++
id = "01M9RD4CGKGJJ5Q64A21K1M3N3"
title = "Native helper join writes access lines sshd ignores for an administrator account"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-13T19:12:33Z"
updated = "2026-12-14T18:29:20Z"

[[acceptance]]
text = "Given a Windows-native helper whose ssh login account is an administrator, When goway-setup joins a circle, Then access lines go to administrators_authorized_keys or the exact elevated command is printed"
bound = true
+++

circle access was run without --windows-admin.
