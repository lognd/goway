+++
id = "01M9P1VH7JV0127G7HSGG0NSWR"
title = "doctor fails with os error 206: the command line is too long"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-12T21:16:59Z"
updated = "2026-12-12T22:56:50Z"
idempotency_key = "helper-setup-2"

[[acceptance]]
text = "Given a Windows client, When goway doctor runs, Then no ssh command line exceeds the Windows limit"
bound = true
+++

doctor puts large scripts, base64 encoded, on the ssh command line, over the Windows 32767 character limit.
