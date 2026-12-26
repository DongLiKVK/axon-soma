const { Router } = require("./router");
const handlers = require("./handlers");
const { attachRoutes } = require("./middleware");

function createApp() {
  const router = new Router();
  attachRoutes(router, handlers);
  return router;
}

module.exports = { createApp };
