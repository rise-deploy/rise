---
title: "Connecting AI agents (MCP)"
description: "Register Rise's MCP endpoint in Claude Code or another MCP client, sign in once, and let the agent set up and operate your projects."
---

## When to use this

You want an AI agent (Claude Code, claude.ai, or another MCP client) to create
and configure Rise projects for you: environments, variables, generated
secrets, service accounts, domains, and to inspect, stop and roll back
deployments. You register one URL, sign in to Rise in your browser, and choose
what the agent may do. No CLI install and no pasted token.

The connector **can't deploy new code**: building an image needs your source
tree. For that it hands over to the [`rise` CLI](/docs/user-guide/getting-started/)
(see [Deploying](#deploying)). Your Rise operator turns the connector on
(`mcp.enabled`); if `https://<rise>/mcp` answers `404`, it is off.

## Connect

The endpoint is your Rise URL followed by `/mcp`.

**Claude Code**

```bash
claude mcp add --transport http rise https://rise.example.com/mcp
```

Then run `/mcp` in Claude Code and choose **Authenticate**.

**claude.ai**: *Settings → Connectors → Add custom connector*, with the same URL.

**Other clients**: any client that supports remote MCP servers with OAuth
works. Rise publishes the metadata clients discover from the `401` at `/mcp`
and supports both Client ID Metadata Documents and Dynamic Client
Registration.

Your browser opens Rise's **Connect an app** page. It shows which app is asking
(a verified publisher host, or a warning that the name is the app's own
claim) and lets you decide:

- **Existing projects**: every project you can manage, or only the projects
  and environments you list, each with a preset or individual permissions.
- **Create projects**: whether it may create projects, and what it may do on
  the projects it creates (`manage` by default, or `read`).
- **Sign in the Rise CLI for you**: whether it may ask you to sign in a CLI,
  and the most that CLI may hold. This is how an agent deploys, so pick a limit
  that deploys (`develop`, the default, `deploy`, `admin` or full access):
  `manage` and `read` don't. A sign-in asking for more than the limit is
  refused. Tick **Don't ask me each time** to let the agent sign in a CLI, and
  so deploy, on its own (up to `develop`; higher limits always ask).
- **Delete without asking**: whether it may delete projects and environments
  it manages without your confirmation.

You don't have to get this right up front: when the agent needs more, it asks
with `request_access`, saying why, and you confirm or deny on a Rise page.

A connector never deploys and never reads secret values, whatever you choose.
Approving needs a recent sign-in; Rise asks you to sign in again if yours is
older than a few minutes.

## What the agent can do

| Area | Tools |
|---|---|
| Account | `whoami` |
| Projects | `list_projects`, `get_project`, `create_project`, `update_project`, `delete_project`¹ |
| Teams | `list_teams` (owners for new projects) |
| Environments | `list_environments`, `create_environment`, `update_environment`, `delete_environment`¹ |
| Variables | `list_env_vars`, `set_env_var`, `delete_env_var`, `generate_secret`, `request_secret`¹ |
| Service accounts | `list_service_accounts`, `create_service_account`¹, `update_service_account`¹, `delete_service_account` |
| Domains | `list_domains`, `add_domain`, `remove_domain` |
| Deployments | `list_deployments`, `get_deployment`, `get_deployment_logs`, `stop_deployment`, `stop_deployment_group`, `rollback_deployment` |
| CLI | `approve_cli_login`¹, `get_confirmation_status` |
| More access | `request_access`¹ (projects, permissions, CLI sign-in limit; never deploy or secret values) |

¹ Waits for you to confirm in the browser (below).

Every call goes through the same permission checks as the CLI, bounded by what
you approved. A project the agent creates is added to its access right away.

### Secrets the agent never sees

- `generate_secret` makes Rise generate a random value (bytes, UUID or
  password) and store it as a protected secret. Nobody, the agent included,
  can read it back; deployments receive it as an environment variable.
- `request_secret` is for values only you have, such as a third-party API key.
  You type the value on a Rise confirmation page, and it goes
  straight to Rise.

`set_env_var` with `secret: true` also stores a secret, but the agent wrote
the value, so it has seen it.

### Confirmations

Deleting a project or environment, entering a secret, creating or changing a
service account (whoever it trusts can deploy code that reads the project's
secrets), signing in a CLI, and giving the agent more access need your confirmation on a Rise page, `https://<rise>/connect/confirm/…`.
Clients that support it (URL-mode elicitation) offer to open the page for you
and get the outcome when you're done; with others, the agent gives you the link
and checks back with `get_confirmation_status`. Open it while signed in to
Rise, check what it does, and confirm or deny. A page expires after 15 minutes.

#### Working without confirmations

To let an agent build and deploy without stopping, allow CLI sign-ins and
deletes without asking, when you connect it or later: ask the agent to request
it. Its access and CLI limit still apply, and disconnecting it still signs out
its CLIs. Know what you accept:

- Text the agent reads (a web page, an issue, a README) could trick it into
  signing in someone else's CLI or deleting a project.
- An agent that can deploy can read the project's secrets through the code it
  deploys.

So give such an agent only the projects it works on, not production ones.
Secrets you enter, service accounts, more access, and CLI sign-ins with a
`manage`, `admin` or full-access limit always need your confirmation.

## Deploying

To deploy, the agent signs in a CLI with your confirmation:

1. If `rise` isn't installed, it installs the version matching your Rise
   server with `curl -fsSL https://<rise>/cli/install.sh | sh`.
2. It runs `rise login --device --url <rise>` (optionally
   `--scope <project>=deploy`) and passes the printed code to
   `approve_cli_login`. If the login asks for more than your CLI limit, such as
   reading secret values, the agent gives you the login's own link instead, and
   you decide there.
3. You open the confirmation page, check that the code matches the terminal,
   and confirm. Skipped if you allowed sign-ins without asking.
4. The CLI is signed in with at most the access you allowed the connector to
   approve, and the agent runs `rise deployment create <project>`.

A CLI signed in this way stays signed in only while the connector is connected.

## Disconnect

Your **Profile** page lists **Connected apps** with their access and last use.
**Disconnect** ends the connection at once, and signs out the CLIs it
approved. Connections also end after 30 days unused and after 90 days at most
(your operator may change these), after which you connect again.
