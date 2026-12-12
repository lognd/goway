+++
id = "01M9P1VHF90N5SM27B8BBGQ04G"
title = "doctor diagnoses a Windows side for a plain Linux helper"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-12T21:17:00Z"
updated = "2026-12-12T22:56:50Z"
idempotency_key = "helper-setup-3"

[[acceptance]]
text = "Given a helper known to be plain Linux, When doctor runs, Then no Windows side diagnosis is made"
bound = true
+++

doctor logs 'Windows ssh answers but refuses the login host=NAME-windows' for a helper that is not WSL.
