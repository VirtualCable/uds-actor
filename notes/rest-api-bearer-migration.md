# REST API Bearer migration (out of `actor_v3`)

## Scope

This note covers the **non-`actor_v3` REST endpoints** the actor
currently uses.  Those endpoints live in `crates/shared/src/broker/api/`
and are reached via `UdsBrokerApi`.  The full list of paths is:

- `GET  auth/auths` — list authenticators
- `POST auth/login` — obtain a session token
- `POST register`    — register the actor (uses the session token from
  `/auth/login` as a credential in a header, see below)
- `POST initialize`  — initialize the actor (anonymous, token in body)
- `POST ready`       — actor is ready (anonymous, token in body)
- `POST unmanaged`   — same as `ready` for unmanaged actors
- `POST ipchange`    — IP changed notification (anonymous, token in body)
- `POST login`       — UDS-side login (anonymous, token in body)
- `POST logout`      — UDS-side logout (anonymous, token in body)
- `POST log`         — log forwarding (anonymous, token in body)

`actor_v3` itself is out of scope and **will not be migrated** before
the v6 release.

## Current authentication model (v4/v5)

- `auth/login` returns a session token.  A v4 broker returns a bare
  session key; a v5 broker returns it tagged (`ses-…`).
- `register` is the **only** call that authenticates with a header.  A
  tagged token (`ses-`, `uat-`, `sk-`) goes as `Authorization: Bearer
  <token>`; a bare one (v4 broker) keeps `X-Auth-Token: <session_key>`.
- All other `actor_v3` endpoints are anonymous on the server side; the
  actor identifies itself via a `token` field embedded in the JSON
  body of the request (the server-issued master/own token).

## Target authentication model (v6+, post-`actor_v3`)

Server-side, in v5.0 we are introducing the bearer scheme:

```
Authorization: Bearer <scheme>-<value>
```

with two known schemes:

- `ses-…` — session token, returned by `/auth/login`
- `sk-…`  — secret key, bound to a registered `Server` row (today used
  only by tunnel actors; not by the legacy REST endpoints listed
  above)

The legacy `X-Auth-Token` header will continue to work during v5/v6
(COMPAT mode) and is expected to be removed in v7 (NO_COMPAT).

## What needs to change in the actor

When we move the legacy REST endpoints listed at the top of this note
to the new model, the following touch points need to be revisited:

1. **`crates/shared/src/broker/api/block.rs`** — done in v5.0:
   `register()` picks the header with `auth_token_header()`
   (`broker/api/mod.rs`) from the token's tag, as described above.

2. **`crates/shared/src/broker/api/mod.rs`** — `api_login()`
   currently returns the raw `response.token`.  Keep it that way for
   now (the server emits `ses-<session_key>` but the actor still passes
   it through unmodified).  When the actor itself starts using
   `Authorization: Bearer`, we will need to make sure the prefix is
   preserved on round-trip — i.e. **do not strip it** in the actor.

3. **No other actor code path uses a header credential.**  The body
   `token` field for the anonymous endpoints carries the
   server-issued master/own token, which is *not* prefixed and does
   not need to be.

## Status

`register` was migrated in v5.0, as part of the authentication
hardening.  `X-Auth-Token` is still sent to v4 brokers, whose tokens
carry no tag.

## How to verify nothing has regressed in v5.0

1. Build and install v5.0 server.
2. Run the actor against it: install, authenticate, register, and
   perform at least one UDS-side login + logout.
3. Observe that the actor sends `Authorization: Bearer ses-…` on
   `register` and that `register` succeeds.
4. Against a v4 broker, observe that `register` still sends the bare
   token as `X-Auth-Token` and succeeds.
