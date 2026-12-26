import { formatLog } from "./logger.mjs";

export function logJob(jobId) {
  return formatLog("INFO", `job ${jobId}`);
}
