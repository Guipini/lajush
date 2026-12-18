# lajush site

Static landing page for lajush. Plain HTML and CSS, no build step and no
JavaScript.

Content presents product advantages: current version, supported
platforms, the two MCP tools, and the full measured comparison against
fastsh, native Git Bash and PowerShell 7. Performance claims carry the
run, version, date, method and sample count that produced them.

The `Deploy site to GitHub Pages` workflow runs on `workflow_dispatch`
and on pushes to `dev` that touch `site/**` or the workflow itself.
GitHub Pages must be enabled with source "GitHub Actions" before the
first deploy.
