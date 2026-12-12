+++
id = "01M9P1VH06BZ5CV2MV83C0D3GP"
title = "PowerShell exec shell on a Unix-kind helper mangles the bash command line"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-12T21:16:59Z"
updated = "2026-12-12T22:56:49Z"
idempotency_key = "helper-setup-1"

[[acceptance]]
text = "Given a helper whose exec shell is PowerShell, When goway probes and runs on it, Then the probe parses and the command's exit code is returned"
bound = true
+++

A Windows host whose OpenSSH exec shell is PowerShell, with bash being WSL, answers status, doctor and run with 'unexpected probe output' and a dump of shell variables: PowerShell 5.1 mangles the inner quotes of the bash -c line.
