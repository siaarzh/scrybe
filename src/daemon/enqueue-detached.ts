import { enqueue } from "./queue.js";
import type { DropReason, QueueRequest } from "./queue.js";

/**
 * Enqueue without waiting for the job to start, so a poller never holds its poll slot while the queue is busy or paused.
 * A rejection known at once (queue full) is thrown; a later one goes to `onLateError`.
 * Resolves to the reason the queue dropped the request, or null when it was queued (or folded into a queued job).
 */
export async function enqueueDetached(req: QueueRequest, onLateError: (err: Error) => void): Promise<DropReason | null> {
  let dropped: DropReason | null = null;
  const started = Promise.resolve(enqueue({ ...req, onDropped: (reason) => { dropped = reason; } }));
  await Promise.race([started, Promise.resolve().then(() => undefined)]);
  started.catch((err: unknown) => onLateError(err instanceof Error ? err : new Error(String(err))));
  return dropped;
}
