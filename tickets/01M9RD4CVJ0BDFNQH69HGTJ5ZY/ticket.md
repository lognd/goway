+++
id = "01M9RD4CVJ0BDFNQH69HGTJ5ZY"
title = "The distro goway wrapper runs circle commands with the Windows identity"
type = "bug"
category = "done"
outcome = "done"
priority = "high"
reporter = "lognd"
created = "2026-12-13T19:12:33Z"
updated = "2026-12-14T18:29:21Z"

[[acceptance]]
text = "Given a WSL helper without a Linux goway, When goway-setup joins a circle, Then nothing is written under the Windows identity, and uninstall accepts the wrapper in the journal"
bound = true
+++

The wrapper execs goway.exe; validate_journal also did not expect the wrapper.
