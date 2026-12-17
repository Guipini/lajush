# lajush site

Static landing page for lajush. Plain HTML and CSS, no build step and no
JavaScript.

Content mirrors the repository README: current version, supported
platforms, the two MCP tools, and the known limitations. Performance
claims need measured numbers in the README first.

Deployment is manual only. The `Deploy site to GitHub Pages` workflow
runs on `workflow_dispatch` and never on push or merge. GitHub Pages
must be enabled with source "GitHub Actions" before the first deploy.
