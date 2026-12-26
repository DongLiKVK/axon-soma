import { formatLog } from "./logger.mjs";

export function logRequest(path) {
  return formatLog("INFO", `req ${path}`);
}
