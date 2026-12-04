# Release and environment evidence

Pinned `fda0d32f1aa921c5db8b53104da0f7adcce0f69e`, image `sha256:d12c283d75a24bf05fc7ef6019285b933c665483d1c255743832e7b175435c2b`. Docker hosted the isolated release and the actual local MCP sandbox sent the HTTP/provider requests over private loopback. The candidate source and image were independently checked. The public traces omit vault entries, cookies, bearer keys, owner data, local paths, messages and private upstream URLs.

The previous credential-free exact-release run passed all three merged-main CI jobs, **1,220 primary Rust tests**, Docker runtime smoke, **8 MCP HTTP checks**, and a clean companion run of **10 HTTP, 25 direct Chromium, and 26 SSH-backed fixture groups**. The intermittent first repaint after a simulated browser worker crash was preserved under #1777. Current live tests used Meta AI for two requests and ChatGPT for one. Deployment was withheld and the installed release remained unchanged.

Reproduce offline with `scripts/docker-main-e2e.sh` on a clean checkout of the pinned merged commit. Use the documented private test networking for MCP HTTP tests and the non-root, sandboxed companion for native browser/SSH fixtures. The host OpenCode evidence is on the separate OpenCode branch.
