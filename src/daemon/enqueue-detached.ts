import { enqueue } from "./queue.js";
import type { QueueRequest } from "./queue.js";

/**
 * Enqueue without waiting for the job to start, so a poller never holds its poll slot while the queue is busy or paused.
 * A rejection known at once (queue full) is thrown; a later one goes to `onLateError`.
 */
export async function enqueueDetached(req: QueueRequest, onLateError: (err: Error) => void): Promise<void> {
  const started = Promise.resolve(enqueue(req));
  await Promise.race([started, Promise.resolve().then(() => undefined)]);
  started.catch((err: unknown) => onLateError(err instanceof Error ? err : new Error(String(err))));
}
