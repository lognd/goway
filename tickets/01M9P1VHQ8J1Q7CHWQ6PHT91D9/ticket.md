+++
id = "01M9P1VHQ8J1Q7CHWQ6PHT91D9"
title = "A few mistyped passwords lock goway add out with no way to reset"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-12T21:17:00Z"
updated = "2026-12-12T22:56:51Z"
idempotency_key = "helper-setup-4"

[[acceptance]]
text = "Given a throttled host, When goway add --reset-throttle runs, Then the next attempt is allowed"
bound = true
+++

auth-failures.json blocks goway add for minutes and only deleting the file resets it.
