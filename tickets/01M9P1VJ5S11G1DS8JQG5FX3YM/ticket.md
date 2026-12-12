+++
id = "01M9P1VJ5S11G1DS8JQG5FX3YM"
title = "Footprint figures do not say where they come from and stale peaks never expire"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-12T21:17:00Z"
updated = "2026-12-12T22:56:52Z"
idempotency_key = "helper-setup-6"

[[acceptance]]
text = "Given an old recorded peak, When the estimate is made, Then it is ignored and the message names the source of each figure"
bound = true
+++

Disk estimates changed between runs (22.5 GiB then 16.5 GiB) and recorded peaks kept holding a repository back.
