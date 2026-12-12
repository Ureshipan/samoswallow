# Static mini-app publisher

This companion deploys individually approved HTML documents to one dedicated samoswallow application. Each document has an immutable public URL. Use a separate HTTPS origin from the owner portal. The shared repository contains the fixed build recipe and approved HTML files. JavaScript runs in the visitor’s browser.

Run `python3 publish.py init /path/to/miniapps` to initialize a dedicated local Git repository. Give samoswallow read-only clone access to its main branch. Register that repository as an application, point the dedicated domain at samoswallow and use the normal deployment workflow. The Samos Assistant installer automates these steps for miniapps.gauter.ru.

The caller supplies a private config file containing `origin` (the HTTPS origin), `hook` (the project's loopback webhook URL) and `secret` (its signing secret). Keep this file outside Git and outside the build context. Pass an approved document to `python3 publish.py publish /path/to/miniapps --config /path/to/config.json` as a JSON object on standard input. Fields are `id` (32 lowercase hex characters), `html` (a UTF-8 document up to 64 KiB), and `sha` (the SHA-256 digest of the exact HTML bytes).

The command commits the file, signs a push event, and waits for the deployed bytes to match at the public HTTPS address. Retrying the same document is safe. Inspect the project's build history in samoswallow for failures. The static server serves only health and exact document URLs. The response CSP runs inline scripts in a sandbox and blocks fetch, external subresources and form submissions. Rollback uses samoswallow's existing project-level revisions.
