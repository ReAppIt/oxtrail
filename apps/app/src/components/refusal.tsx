import { CircleAlert } from "lucide-react";

/** The server's refusal beside the control it names; the control points here with `aria-describedby`. */
export function Refusal({ id, message }: { id: string; message: string }) {
  return (
    <p id={id} role="alert" className="flex items-center gap-1 text-sm text-destructive">
      <CircleAlert aria-hidden className="size-4 shrink-0" />
      {message}
    </p>
  );
}
