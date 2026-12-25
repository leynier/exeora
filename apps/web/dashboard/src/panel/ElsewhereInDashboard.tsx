import { useEffect, useRef } from "react";
import { Navigate, useLocation } from "react-router";

/** Opens the dashboard where a link pointed, then comes back. */
export function ElsewhereInDashboard({ open }: { open: (path: string) => void }) {
  const location = useLocation();
  const target = `${location.pathname}${location.search}`;
  // Once per target: StrictMode runs effects twice in development.
  const opened = useRef<string | null>(null);

  useEffect(() => {
    if (opened.current === target) return;
    opened.current = target;
    open(target);
  }, [target, open]);

  return <Navigate to="/workspace" replace />;
}
