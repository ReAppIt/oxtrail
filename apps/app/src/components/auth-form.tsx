import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { CircleAlert } from "lucide-react";
import {
  type ComponentProps,
  type FormEvent,
  type ReactNode,
  useEffect,
  useRef,
  useState,
} from "react";

import { ModeToggle } from "@/components/mode-toggle";
import { ApiError } from "@/lib/api";

/** Centered page for signing in and signing up. */
export function AuthPage({
  title,
  intro,
  children,
}: {
  title: string;
  intro?: ReactNode;
  children: ReactNode;
}) {
  return (
    <main className="grid min-h-svh place-items-center px-4 py-8">
      <div className="w-full max-w-sm">
        <div className="mb-8 flex items-center justify-between">
          <span className="text-lg font-semibold">Oxtrail</span>
          <ModeToggle />
        </div>
        <h1 className="text-2xl font-semibold">{title}</h1>
        {intro ? <p className="mt-2 text-sm text-muted-foreground">{intro}</p> : null}
        <div className="mt-6">{children}</div>
      </div>
    </main>
  );
}

/** A labelled input; its hint and error come before it and describe it. */
export function Field({
  id,
  label,
  hint,
  error,
  ...input
}: { id: string; label: string; hint?: string; error?: string } & ComponentProps<"input">) {
  const hintId = hint ? `${id}-hint` : undefined;
  const errorId = error ? `${id}-error` : undefined;
  return (
    <div className="grid gap-1">
      <Label htmlFor={id}>{label}</Label>
      {hint ? (
        <p id={hintId} className="text-xs text-muted-foreground">
          {hint}
        </p>
      ) : null}
      {error ? (
        <p id={errorId} className="flex items-center gap-1 text-xs text-destructive">
          <CircleAlert aria-hidden className="size-3.5 shrink-0" />
          {error}
        </p>
      ) : null}
      <Input
        id={id}
        name={id}
        aria-invalid={error ? true : undefined}
        aria-describedby={[hintId, errorId].filter(Boolean).join(" ") || undefined}
        {...input}
      />
    </div>
  );
}

const FIELD_OF_CODE: Record<string, string> = {
  invalid_name: "name",
  invalid_email: "email",
  email_taken: "email",
  invite_email: "email",
  invalid_label: "label",
  password_length: "password",
  password_common: "password",
};

/** Submits once at a time; on failure shows the error by its field and in a focused summary. */
export function useAuthSubmit(
  send: (form: FormData) => Promise<unknown>,
  onDone: () => Promise<void>,
) {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<{ message: string; field?: string; attempt: number }>();
  const summary = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (failure) summary.current?.focus();
  }, [failure]);

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) return;
    setPending(true);
    try {
      await send(new FormData(event.currentTarget));
      setFailure(undefined);
      await onDone();
    } catch (error) {
      const message =
        error instanceof ApiError
          ? error.message
          : "Oxtrail can't be reached. Check your connection and try again.";
      const field =
        error instanceof ApiError ? (error.attr ?? FIELD_OF_CODE[error.code]) : undefined;
      setFailure((previous) => ({ message, field, attempt: (previous?.attempt ?? 0) + 1 }));
    } finally {
      setPending(false);
    }
  }

  const errorSummary = failure ? (
    <div
      ref={summary}
      role="alert"
      tabIndex={-1}
      className="mb-6 flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/5 p-3 text-sm outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <CircleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-destructive" />
      <span>{failure.message}</span>
    </div>
  ) : null;

  const fieldError = (field: string) => (failure?.field === field ? failure.message : undefined);

  return { pending, onSubmit, errorSummary, fieldError };
}

export function text(form: FormData, name: string) {
  const value = form.get(name);
  return typeof value === "string" ? value : "";
}
