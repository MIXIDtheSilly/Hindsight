# Test Program: Sign in with Hindsight, end to end

A pretend program site that signs people in with Hindsight, so you can see the whole flow and
what an app can read. One file, no dependencies, Node 18 or newer.

```sh
node examples/oauth-demo/server.mjs
```

Then open http://localhost:3000. The first time, it asks you to register it:

1. In Hindsight, open Settings → OAuth apps, press **New app**, and make one with the
   redirect URI `http://localhost:3000/callback`.
2. Paste the client id and secret into the page. They're kept in `.demo-app.json` beside this
   file, which git ignores.

Then pick the scopes, sign in, and allow it. The page shows:

- your profile from `/oauth/userinfo`, and your projects, time and last 7 days from
  `/api/v1/my/*`. Each is read whatever you granted, so a scope you left out shows as the 403
  a real app would get;
- the tokens, with buttons to refresh them, replay an old refresh token (Hindsight takes that
  as theft and revokes the whole chain), and revoke them;
- every request the app made to Hindsight, in order, with tokens shortened.

`HINDSIGHT_URL` (default `http://localhost:8080`) and `PORT` (default `3000`) change where it
points and listens. See [https://hindsight.mixidthesilly.dev/docs/developers/api/oauth](https://hindsight.mixidthesilly.dev/docs/developers/api/oauth) for the flow itself.
