Refactor the JavaScript router across `src/`:

1. Rename `Router.prototype.registerRoute` to `mountEndpoint`.
2. Change its signature from `(method, path, handler)` to `({ method, path, handler, auth = false })`.
3. In `dispatch(req)`, when `found.auth` is truthy and `!req.user`, return `{ status: 401, body: "unauthorized" }`.
4. Update `src/middleware.js` so `/health` is public and `/secret` sets `auth: true`.
5. Zero references to `registerRoute` may remain in `src/`.
