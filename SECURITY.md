# Security Policy

## Supported versions

Only the latest release receives security fixes. The project has not reached version 1.0, and no older release is
supported.

## What counts as a vulnerability

virtmanager-mcp limits an agent to what the operator's config grants. A flaw that lets an agent go beyond that grant is
a vulnerability. Examples:

- an agent reaches a VM, storage pool or host directory outside the config grant;
- an agent claims a VM it does not own;
- a delete removes a volume outside `disk_pool`;
- the HTTP transport accepts a request without the token.

These are not vulnerabilities:

- anything a user in the `libvirt` group can already do, because that group is effectively root on the host;
- an agent doing what its grant permits, because inside the grant an agent can do what the operator could do in
  virt-manager.

## Reporting a vulnerability

Please do not open a public issue for a suspected security vulnerability.

Report it privately through GitHub's private vulnerability reporting:
<https://github.com/jonatsu/virt-manager-mcp/security/advisories/new>

Include:

- Affected version, commit, or branch
- Steps to reproduce
- Impact and likely severity
- Any known workaround
- Your config with secrets removed, and the transport you used, stdio or HTTP

## What happens next

I reply in the advisory as soon as I can. This is a one-person project, so it has no fixed response time. I coordinate
disclosure with you after a fix or mitigation is available. When the fix ships, I tell you in the advisory which
release has it, and I list it under `### Security` in [`CHANGELOG.md`](CHANGELOG.md).
