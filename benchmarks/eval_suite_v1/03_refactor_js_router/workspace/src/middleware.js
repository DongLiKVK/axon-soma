function attachRoutes(router, handlers) {
  router.registerRoute("GET", "/health", handlers.healthHandler);
  router.registerRoute("GET", "/secret", handlers.secretHandler);
}

module.exports = { attachRoutes };
