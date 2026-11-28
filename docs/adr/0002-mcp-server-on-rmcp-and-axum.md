---
status: accepted
date: 2026-11-28
---

# Serve MCP with the rmcp SDK, mounted on axum for HTTP

## Context and Problem Statement

msgarc exposes five read-only tools to LLM clients over MCP, on stdio (`msgarc mcp`) and on Streamable HTTP served by the daemon (C5, IC2). The baseline protocol version is 2026-07-28, which drops the `initialize` handshake and sessions, and legacy clients (2025-11-25 and earlier) must still connect, because Claude Code falls back to them with `MCP_PROTOCOL_NEGOTIATION=legacy`. The HTTP side needs a Bearer token check, an `Origin` and `Host` check and a body size limit in front of the protocol. Which implementation of the protocol does msgarc use?

## Decision Drivers

- Both protocol generations on both transports, without sessions.
- Header and body consistency checks, `server/discover` and `resultType` of 2026-07-28 are handled, not written by hand.
- The HTTP transport accepts middleware for authentication and limits.
- Rust, so that the daemon stays one static binary per platform.

## Considered Options

- rmcp, the official Rust SDK, with its Streamable HTTP service mounted on axum
- A JSON-RPC handler written in msgarc for the subset of MCP it uses

## Decision Outcome

Chosen option: "rmcp, the official Rust SDK, with its Streamable HTTP service mounted on axum", because it implements both protocol generations, and Phase 0 showed it working with Claude Code in both modes on both transports.

- rmcp 3.12 with the features `server`, `macros`, `transport-io` and `transport-streamable-http-server`, default features off.
- The HTTP service runs with legacy session mode off and JSON responses on. It is a tower service mounted at `/mcp` in an axum router; the authentication, limit and audit layers are axum middleware around it.
- msgarc writes `list_tools` itself, because the generated handler answers cache hints of `ttlMs` 0 and `cacheScope` `public` ([mcp.md](../design/mcp.md#protocol-version-2026-07-28)).

### Consequences

- Good, because a protocol revision arrives as an SDK update instead of a rewrite of the transport.
- Good, because the tool argument schemas are generated from the Rust argument types, so the schema and the parser cannot disagree.
- Bad, because rmcp and axum bring hyper, tower and their dependencies into the binary.
- Bad, because the SDK sets some behavior that msgarc must override or configure: the cache hints, and the `Origin` check, which rmcp performs only once an allowlist is configured.

### Confirmation

The R8 and IC2 tests in [testing.md](../design/testing.md) run both protocol generations over stdio and HTTP. [Phase 0](../design/phase0-results.md#1-rmcp-server-over-stdio-and-http) recorded the SDK behavior this decision relies on.

## Pros and Cons of the Options

### A JSON-RPC handler written in msgarc

- Good, because it adds no dependency beyond an HTTP server.
- Bad, because both protocol generations, the header and body checks of 2026-07-28 and the legacy handshake would have to be written and kept up to date by hand.
