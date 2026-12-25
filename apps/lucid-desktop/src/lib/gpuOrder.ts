/** This device's entry in `cluster_gpu_order` (`THIS_DEVICE` in lucidd). */
export const THIS_DEVICE = "local";

/**
 * Every device in the order LUCID fills it, matching lucidd's planner: saved
 * entries first, then the remaining helpers in `helpers` order. This device
 * leads unless the saved order places it.
 */
export function orderGpus(helpers: string[], saved: string[]): string[] {
  const known = new Set([THIS_DEVICE, ...helpers]);
  const listed = saved.filter((id) => known.has(id));
  const order = [...listed, ...helpers.filter((id) => !listed.includes(id))];
  return order.includes(THIS_DEVICE) ? order : [THIS_DEVICE, ...order];
}

/** `order` with `id` moved to `index`, or `order` itself when nothing moves. */
export function moveGpu(order: string[], id: string, index: number): string[] {
  const from = order.indexOf(id);
  const to = Math.max(0, Math.min(order.length - 1, index));
  if (from < 0 || from === to) return order;
  const next = order.filter((other) => other !== id);
  next.splice(to, 0, id);
  return next;
}
