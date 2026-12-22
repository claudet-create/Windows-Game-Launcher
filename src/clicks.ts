/**
 * Tells a single click from a double click on one element: the single action waits `delay` ms
 * and is cancelled if a double click arrives first.
 */
export function clickRouter(single: () => void, double: () => void, delay = 220): { click: () => void; dblclick: () => void } {
  let timer: ReturnType<typeof setTimeout> | null = null;
  const cancel = () => {
    if (timer !== null) clearTimeout(timer);
    timer = null;
  };
  return {
    click: () => {
      cancel();
      timer = setTimeout(() => {
        timer = null;
        single();
      }, delay);
    },
    dblclick: () => {
      cancel();
      double();
    },
  };
}
