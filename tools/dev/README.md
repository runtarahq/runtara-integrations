# runtara-dev

Develops a connection type and its agent end to end, without a runtara
server: a connection is saved with its secrets sealed, the agent runs on a
runner, and seal sends its requests to the vendor (or a stand-in for the
vendor's API), as a runtara engine does.

What it runs is runtara's own code, not a copy of it: runtara's schema (its
server's migrations), seal, the connection types of the components
(declared in `connections/` and by agents), the host's outbound service
(`runtara_environment::outbound_http`: the base URL a request is pinned to,
the secret seal attaches or the request it signs) and a test runner with
real `runtara-run` guests.

## Setup

1. runtara beside this repository (`../runtara`, at the commit
   `RUNTARA_REV` names, or at the change you are making to both), with its
   components and its guest process built:

   ```sh
   (cd ../runtara && scripts/build-agent-components.sh && cargo build -p runtara-run)
   ```

2. The components runtara-dev runs, this repository's beside runtara's
   (again after changing an agent or a declaration):

   ```sh
   scripts/dev-components.sh
   ```

3. Docker: the connections are kept in a PostgreSQL container
   (`runtara-integrations-dev-postgres`, with a volume of the same name),
   and seal's key in `.runtara-dev/seal.key`. Both outlive a run;
   `runtara-dev reset` forgets them.

## Use

```sh
alias runtara-dev='cargo run -q -p runtara-dev --'

# A connection, its secret read from an environment variable (never typed
# on the command line, never printed):
STRIPE_KEY=sk_test_… runtara-dev connect stripe_api_key --title "Stripe test" \
  --secret secret_key=STRIPE_KEY
runtara-dev connections

# A capability, against Stripe:
runtara-dev call stripe list-customers --connection <id> --input '{"limit": 3}'

# A capability that needs no connection:
runtara-dev call utils country-name-to-iso-code --input '{"country_name": "Germany"}'

# A stand-in for a type's API (a mock on this machine), instead of the vendor:
runtara-dev --stand-in stripe_api_key=http://127.0.0.1:8080 call stripe list-customers --connection <id>
```

Fields that are no secret go with `--param name=value` (JSON if it parses
as JSON).

## In tests

`runtara_dev::Harness` is the same, for a test: `Harness::start` with a
database (`postgres::Postgres::throwaway()`), a key, the components and any
stand-ins; then `connect` and `call`. `tests/stand_in.rs` runs the Stripe
agent against a stand-in for Stripe's API and checks the key seal attached:

```sh
cargo test -p runtara-dev -- --ignored
```

## Not yet

- OAuth types (`authorize`): the authorization URL, the callback on
  localhost, and the code exchange with the type's hooks
  (`runtara_connections::service::oauth::authorization_request` and
  `authorize`, the hooks placed on the runner).
- A workflow in Runtara Lisp, rather than one capability.
