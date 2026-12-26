function healthHandler() {
  return { status: 200, body: "ok" };
}

function secretHandler(req) {
  return { status: 200, body: `hello ${req.user}` };
}

module.exports = { healthHandler, secretHandler };
