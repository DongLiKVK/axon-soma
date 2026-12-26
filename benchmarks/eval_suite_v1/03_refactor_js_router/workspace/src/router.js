class Router {
  constructor() {
    this.routes = [];
  }

  registerRoute(method, path, handler) {
    this.routes.push({ method: method.toUpperCase(), path, handler });
  }

  dispatch(req) {
    const found = this.routes.find(
      (r) => r.method === req.method.toUpperCase() && r.path === req.path
    );
    if (!found) return { status: 404, body: "not found" };
    return found.handler(req);
  }
}

module.exports = { Router };
