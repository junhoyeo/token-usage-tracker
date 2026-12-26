"use client";

import { useEffect, useRef, type KeyboardEvent, type ReactNode } from "react";
import Link from "next/link";
import { NAV_HEIGHT } from "@/components/layout/Navigation";
import {
  RiArrowDownSLine,
  RiArrowRightUpLine,
  RiCloseLine,
  RiComputerLine,
  RiDatabase2Line,
  RiEyeLine,
  RiKey2Line,
  RiQuestionLine,
  RiUser3Line,
} from "@remixicon/react";
import { settingsPath, settingsSections, type SettingsSection } from "@/lib/settingsSections";
import styles from "./SettingsFrame.module.css";

// BoardUI's MIT settings rail, adapted for linkable pages rather than a modal.
const sections = {
  account: { label: "Account", icon: RiUser3Line },
  visibility: { label: "Visibility", icon: RiEyeLine },
  devices: { label: "Devices", icon: RiComputerLine },
  tokens: { label: "API tokens", icon: RiKey2Line },
  data: { label: "Data controls", icon: RiDatabase2Line },
};

interface MenuProps {
  active: SettingsSection;
  counts: { devices?: number; tokens?: number };
  onSelect: (section: SettingsSection) => void;
}

function moveFocus(event: KeyboardEvent<HTMLElement>) {
  if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
  const links = Array.from(event.currentTarget.querySelectorAll<HTMLAnchorElement>("a[aria-current]"));
  const index = links.findIndex((link) => link === event.target);
  if (index < 0) return;
  let next: number;
  switch (event.key) {
    case "ArrowUp": next = (index - 1 + links.length) % links.length; break;
    case "ArrowDown": next = (index + 1) % links.length; break;
    case "Home": next = 0; break;
    case "End": next = links.length - 1; break;
    default: return;
  }
  event.preventDefault();
  links[next].focus();
}

function SectionMenu({ active, counts, onSelect, onDismiss }: MenuProps & { onDismiss?: () => void }) {
  return (
    <nav aria-label="Settings sections" className={styles.menu} onKeyDown={moveFocus}>
      <div className={styles.caption}>
        Settings
        {onDismiss && (
          <button className={styles.dismiss} type="button" aria-label="Close menu" onClick={onDismiss}>
            <RiCloseLine size={20} aria-hidden />
          </button>
        )}
      </div>
      {settingsSections.map((id) => {
        const { icon: Icon, label } = sections[id];
        const count = id === "devices" || id === "tokens" ? counts[id] : undefined;
        return (
          <div key={id}>
            {id === "devices" && <div className={styles.subheading}>Access &amp; data</div>}
            <a
              href={settingsPath(id)}
              aria-current={active === id ? "page" : "false"}
              className={styles.item}
              onClick={(event) => {
                if (event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
                // An in-page switch is not a route fetch. Do not start the
                // document-level navigation progress bar for a handled click.
                event.preventDefault();
                event.stopPropagation();
                onDismiss?.();
                onSelect(id);
              }}
            >
              <Icon size={20} aria-hidden />
              <span>{label}</span>
              {count != null && <span className={styles.count} aria-hidden="true">{count}</span>}
            </a>
          </div>
        );
      })}
      <div className={styles.support}>
        <Link href="/contact" className={styles.item} prefetch={false}>
          <RiQuestionLine size={20} aria-hidden />
          Help &amp; support
          <RiArrowRightUpLine className={styles.arrow} size={16} aria-hidden />
        </Link>
      </div>
    </nav>
  );
}

export function SettingsFrame({ username, children, ...menu }: MenuProps & {
  username: string;
  children: ReactNode;
}) {
  const drawer = useRef<HTMLDialogElement>(null);
  const rail = useRef<HTMLDivElement>(null);
  const frame = useRef<HTMLDivElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const current = sections[menu.active];
  const previous = useRef(menu.active);

  useEffect(() => {
    // A native modal remains modal when hidden by CSS. Close it on a switch
    // to the desktop layout, including rotation and browser zoom changes.
    function closeOnDesktop() {
      if (drawer.current?.open && rail.current?.getClientRects().length) drawer.current.close();
    }
    window.addEventListener("resize", closeOnDesktop);
    return () => window.removeEventListener("resize", closeOnDesktop);
  }, []);

  useEffect(() => {
    if (previous.current === menu.active) return;
    previous.current = menu.active;
    if (drawer.current?.open) drawer.current.close();
    const shell = frame.current;
    if (shell && shell.getBoundingClientRect().top < NAV_HEIGHT) shell.scrollIntoView({ block: "start" });
    // Keep focus on the desktop link for arrow navigation. On mobile, announce
    // the new heading rather than the generic button that opened the menu.
    if (!rail.current?.contains(document.activeElement)) heading.current?.focus({ preventScroll: true });
  }, [menu.active]);

  function openMenu() {
    const modal = drawer.current;
    if (!modal) return;
    modal.showModal();
    modal.querySelector<HTMLAnchorElement>('[aria-current="page"]')?.focus();
  }

  return (
    <div className={styles.frame} ref={frame}>
      <div className={styles.rail} ref={rail}>
        <SectionMenu {...menu} />
      </div>
      <div className={styles.content}>
        <header className={styles.titleRow}>
          <div className={styles.selector}>
            <h1 ref={heading} tabIndex={-1}>{current.label}</h1>
            <button
              type="button"
              className={styles.chooser}
              aria-label="Choose settings section"
              aria-haspopup="dialog"
              aria-controls="settings-menu"
              onClick={openMenu}
            >
              <RiArrowDownSLine size={20} aria-hidden />
            </button>
          </div>
          <Link className={styles.profile} href={`/u/${encodeURIComponent(username)}`} prefetch={false}>
            View profile <RiArrowRightUpLine size={16} aria-hidden />
          </Link>
        </header>
        {children}
      </div>
      <dialog
        id="settings-menu"
        ref={drawer}
        aria-label="Settings"
        className={styles.drawer}
        onClick={(event) => {
          if (event.target === event.currentTarget) event.currentTarget.close();
        }}
      >
        <SectionMenu {...menu} onDismiss={() => drawer.current?.close()} />
      </dialog>
    </div>
  );
}
