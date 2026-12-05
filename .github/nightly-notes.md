This is a preview, not a stable release. Keep your stable installation and run
nightly from a separate location. Download the executable and its `.sha256`
file for your platform and verify the checksum before running it.

## What's new

- ACP v2 includes pasted images in the user's message both live and after resuming a session.
- ACP v2 queues prompts submitted during a turn and starts them in submission order when the session is ready.
- Credential-free HTTPS fetches send browser navigation headers without changing OS certificate verification or network permission checks.

## What to test

- Download and verify the asset for your platform, then run it by path with `--version` and `--help`.
- In an ACP v2 client, paste a small image with some text. Compare the live message with the same message after you resume the session.
- In an ACP v2 client that can submit prompts mid-turn, send two short follow-ups before the active turn ends. Check that they start once each and in submission order.
