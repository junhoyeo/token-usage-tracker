"use client";

import { type FormEvent, useId, useLayoutEffect, useRef, useState } from "react";
import { RiDatabase2Line, RiErrorWarningLine, RiUserUnfollowLine } from "@remixicon/react";
import { Button, Input, Notice, SettingsGroup, SettingsRow } from "@/components/boardui";
import styles from "./DataPanel.module.css";

const deletions = {
  "submitted-data": {
    title: "Delete submitted data?",
    review: "Tokscale will remove your daily usage and costs, device records, leaderboard entries, and public profile stats.",
    warning: "Tokscale can’t restore deleted submissions. Your local files, account, and API tokens stay intact. You can submit usage again at any time.",
    phrase: "delete my data",
  },
  account: {
    title: "Delete your account?",
    review: "You’ll lose your Tokscale profile, submitted data, and leaderboard entries. Your API tokens will stop working and you’ll be signed out everywhere.",
    warning: "This also deletes every group you created, even if you transferred ownership. Tokscale won’t reserve your username. You can’t undo this.",
    phrase: "delete my account",
  },
};

type Target = keyof typeof deletions;

function DeleteDialog({ target, onCancel, onDataDeleted }: {
  target: Target;
  onCancel: () => void;
  onDataDeleted: () => void;
}) {
  const id = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  const [step, setStep] = useState(1);
  const [confirmation, setConfirmation] = useState("");
  const [status, setStatus] = useState<"idle" | "pending" | "error">("idle");
  const { title, review, warning, phrase } = deletions[target];
  const pending = status === "pending";
  const canDelete = step === 3 && confirmation.trim().toLowerCase() === phrase && !pending;

  useLayoutEffect(() => {
    const modal = dialog.current!;
    modal.showModal();
    return () => modal.close();
  }, []);

  useLayoutEffect(() => {
    if (step !== 3) cancel.current?.focus();
  }, [step]);

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!canDelete) return;
    setStatus("pending");
    try {
      const response = await fetch(`/api/settings/${target}`, { method: "DELETE" });
      if (!response.ok) throw new Error("Deletion failed");
    } catch {
      setStatus("error");
      return;
    }
    if (target === "account") {
      window.location.href = "/";
    } else {
      onDataDeleted();
    }
  }

  return (
    <dialog
      ref={dialog}
      role="alertdialog"
      aria-labelledby={`${id}-title`}
      aria-describedby={`${id}-message`}
      className={styles.dialog}
      onCancel={(event) => {
        event.preventDefault();
        if (!pending) onCancel();
      }}
      onClick={(event) => {
        if (!pending && event.target === event.currentTarget) onCancel();
      }}
    >
      <form className={styles.content} onSubmit={submit}>
        <header className={styles.header}>
          <span className={styles.icon}><RiErrorWarningLine size={20} aria-hidden /></span>
          <div>
            <p className={styles.step}>Step {step} of 3</p>
            <h2 id={`${id}-title`}>{title}</h2>
          </div>
        </header>
        {step === 3 ? (
          <div className={styles.field}>
            <label id={`${id}-message`} htmlFor={`${id}-phrase`}>
              Type <strong>{phrase}</strong> to confirm.
            </label>
            <Input
              id={`${id}-phrase`}
              autoFocus
              autoComplete="off"
              autoCapitalize="none"
              autoCorrect="off"
              spellCheck={false}
              disabled={pending}
              value={confirmation}
              onChange={(event) => setConfirmation(event.target.value)}
            />
            {status === "error" && <Notice tone="error">Deletion failed. Please try again.</Notice>}
          </div>
        ) : (
          <p id={`${id}-message`} aria-live="polite">{step === 1 ? review : warning}</p>
        )}
        <div className={styles.actions}>
          <Button ref={cancel} variant="secondary" disabled={pending} onClick={onCancel}>Cancel</Button>
          {step === 3 ? (
            <Button type="submit" variant="danger" disabled={!canDelete} aria-busy={pending}>
              {pending ? "Deleting…" : "Delete permanently"}
            </Button>
          ) : (
            <Button variant="dangerQuiet" onClick={() => setStep(step + 1)}>
              {step === 1 ? "Continue" : "I understand"}
            </Button>
          )}
        </div>
      </form>
    </dialog>
  );
}

export function DataPanel({ onDataDeleted }: { onDataDeleted: () => void }) {
  const [state, setState] = useState<Target | "data-deleted" | null>(null);

  return (
    <>
      <SettingsGroup title="Permanent deletion">
        <SettingsRow
          icon={RiDatabase2Line}
          label="Submitted data"
          description="Clear usage history and device records. Keep your account and API tokens."
          stack
        >
          <div className={styles.trigger}>
            <Button variant="dangerQuiet" aria-haspopup="dialog" onClick={() => setState("submitted-data")}>
              Delete data
            </Button>
          </div>
        </SettingsRow>
        <SettingsRow
          icon={RiUserUnfollowLine}
          label="Tokscale account"
          description="Delete your profile, submissions, API tokens, and groups you created."
          stack
        >
          <div className={styles.trigger}>
            <Button variant="dangerQuiet" aria-haspopup="dialog" onClick={() => setState("account")}>
              Delete account
            </Button>
          </div>
        </SettingsRow>
        {state === "data-deleted" && <Notice tone="success">Submitted data deleted.</Notice>}
      </SettingsGroup>
      {state && state !== "data-deleted" && (
        <DeleteDialog
          key={state}
          target={state}
          onCancel={() => setState(null)}
          onDataDeleted={() => {
            setState("data-deleted");
            onDataDeleted();
          }}
        />
      )}
    </>
  );
}
