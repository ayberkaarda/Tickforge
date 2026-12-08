"use client";

import { useEffect, useState } from "react";
import { longDate } from "@/lib/format";

/** The reader's local date, filled in after hydration so server and client agree. */
export function Today() {
  const [today, setToday] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setToday(longDate(Date.now())), 0);
    return () => clearTimeout(t);
  }, []);
  return <span className="tf-date">{today}</span>;
}
