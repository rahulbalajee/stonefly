import { useEffect, useRef, useState } from "react";

/**
 * Moves focus to an element after the render that shows it: the error summary after a failed
 * save, a notice after a conflict. Focus must move after React has rendered the element, so
 * the request is a counter that an effect watches.
 */
export function useFocusRequest<T extends HTMLElement>() {
  const ref = useRef<T>(null);
  const [requests, setRequests] = useState(0);
  useEffect(() => {
    if (requests > 0) {
      ref.current?.focus();
    }
  }, [requests]);
  return [ref, () => setRequests((n) => n + 1)] as const;
}
