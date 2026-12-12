+++
id = "01M9P1VHYQC6EFHCJ08K24815H"
title = "goway run does not say how to reach a Linux helper outside the default pool"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-12T21:17:00Z"
updated = "2026-12-12T22:56:51Z"
idempotency_key = "helper-setup-5"

[[acceptance]]
text = "Given only Linux helpers, When goway run finds no host, Then the error prints the goway run --host command"
bound = true
+++

goway run fails with 'linux host, outside the default windows pool' without the command that works.
