# Runtime acceptance and SSH teardown remediation

Main `6317e49bad9fc48ca107ba53bafd7b9b4062fb4e`, ARM64 image `sha256:1c6e2d2bee1f9b5d2b12a2b87a0b9ddac74dc12d31a61c713616cbca2a883315`, UTC run `20261204T230441Z`. The exact packaged image passed the pairing, origin/authorization, request ID, offline readiness and graceful-exit smoke.

Five unchanged SSH Chromium runs produced four passes and one worker-recovery raster timeout. The browser was sandboxed and all requests were intercepted by existing synthetic fixtures. A separately instrumented run exposed a fixture teardown TypeError after Chromium had already produced the correct raster. The SSH2 server-side accepted client supports `end()`. Draft PR #1784 fixes the fixture and adds a signed real-connection regression. The regression failed before the change, then all eight fixture tests passed. All three GitHub CI jobs for the draft passed.

With the teardown fix, a traced SSH run also timed out at the initial raster assertion. A separate direct Chromium run timed out waiting for the recovery stream frame while the same command's SSH phase passed. Later passes are preserved alongside these results. The fixture fix therefore leaves the independent Chromium frame/repaint gate open under #1777.

Reproduction uses the repository's `node browser-login/smoke.mjs <exact-image-binary-wrapper>` and `--through-ssh` with Chromium sandboxing enabled. Trace the lifecycle at worker startup, page/CDP activation, emission and gateway/owner receipt. Keep the existing raster predicate, deadline, and synthetic corpus. Successful traces sometimes show a blank first screencast frame followed by one or more dimension changes and a matching raster. These traces do not identify what occurred during the originally failing raster runs.

## Browser runtime correction and verification

The failing traced SSH attempt had a replacement Chromium context, a ready fixture document and repeated status updates. The only owner-delivered JPEG after restart was white, and the canvas contained the same white raster. This isolated the failure upstream of owner image decode for that run. The exact reason the ordinary screencast went quiet remains unproven.

Draft PR #1785 asks CDP for one asynchronous picture after the initial document navigation. A page switch, a new main document or a newer streamed frame supersedes an in-flight picture. The browser sandbox, SSH security and original raster assertions stay in place. The three engine unit scenarios pass. The combined branch passed 22 JavaScript fixture tests and six unchanged Chromium runs, three direct and three through SSH. The Rust executable was extracted from the exact main image. The worker JavaScript and browser tests came from the feature checkout.

A separate real-runtime regression explicitly suppresses normal screencast frames belonging to the replacement worker while still acknowledging them. The teardown-only branch failed at the original recovery-frame assertion with 23 completed assertions. The corrective branch passed all 26 assertions in the same gated SSH scenario, including the original canvas predicate. The feature remains unmerged.
