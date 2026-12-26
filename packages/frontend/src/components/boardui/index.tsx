"use client";

/**
 * BoardUI (MIT), adapted from application/settings/settings-rows and the
 * button, input, switch and tabs primitives. See NOTICES.txt. The styling
 * is scoped to this surface rather than installing Tailwind's global reset.
 */
import type { ComponentPropsWithRef, ComponentType, ReactNode } from "react";
import { Switch as AriaSwitch, type SwitchProps } from "react-aria-components/Switch";
import {
  Tabs as AriaTabs,
  Tab as AriaTab,
  TabList as AriaTabList,
  TabPanel as AriaTabPanel,
  type TabsProps,
  type TabPanelProps,
} from "react-aria-components/Tabs";
import styles from "./board.module.css";

function cx(...classes: (string | undefined | false)[]) {
  return classes.filter(Boolean).join(" ");
}

type IconComponent = ComponentType<{ className?: string; "aria-hidden"?: boolean | "true" | "false" }>;
type Block = { className?: string; children: ReactNode };

export function SettingsCard({ className, children }: Block) {
  return <div className={cx(styles.card, className)}>{children}</div>;
}

export function SettingsGroup({ title, description, children, className }: Block & {
  title: string;
  description?: ReactNode;
}) {
  return (
    <section className={cx(styles.group, className)}>
      <header className={styles.heading}>
        <h2>{title}</h2>
        {description && <p>{description}</p>}
      </header>
      <SettingsCard>{children}</SettingsCard>
    </section>
  );
}

export function SettingsRow({ label, description, children, icon: Icon, stack, className }: {
  label?: ReactNode;
  description?: ReactNode;
  icon?: IconComponent;
  stack?: boolean;
  children?: ReactNode;
  className?: string;
}) {
  return (
    <div className={cx(styles.row, stack && styles.stack, className)}>
      {label != null && (
        <div className={styles.leading}>
          {Icon && <Icon className={styles.rowIcon} aria-hidden />}
          <div className={styles.copy}>
            <div className={styles.label}>{label}</div>
            {description && <div className={styles.description}>{description}</div>}
          </div>
        </div>
      )}
      {children != null && <div className={label != null ? styles.control : styles.wide}>{children}</div>}
    </div>
  );
}

export function SettingsValueField({ icon: Icon, children, className }: Block & { icon?: IconComponent }) {
  return (
    <div className={cx(styles.value, className)}>
      {Icon && <Icon className={styles.icon} aria-hidden />}
      <span>{children}</span>
    </div>
  );
}

type ButtonProps = ComponentPropsWithRef<"button"> & {
  variant?: "primary" | "secondary" | "ghost" | "danger" | "dangerQuiet";
  size?: "medium" | "small";
  leadingIcon?: IconComponent;
  trailingIcon?: IconComponent;
};

export function Button({
  variant = "primary", size = "medium", leadingIcon: Leading, trailingIcon: Trailing,
  children, className, type = "button", ...props
}: ButtonProps) {
  return (
    <button
      type={type}
      className={cx(styles.button, styles[variant], size === "small" && styles.small, className)}
      {...props}
    >
      {Leading && <Leading className={styles.icon} aria-hidden />}
      {children != null && <span>{children}</span>}
      {Trailing && <Trailing className={styles.icon} aria-hidden />}
    </button>
  );
}

export function Input({ className, ...props }: ComponentPropsWithRef<"input">) {
  return <input className={cx(styles.input, className)} {...props} />;
}

export function Notice({ tone = "info", className, children }: Block & {
  tone?: "error" | "success" | "info";
}) {
  return (
    <div className={cx(styles.notice, styles[tone], className)} role={tone === "error" ? "alert" : "status"}>
      {children}
    </div>
  );
}

/** BoardUI's medium pill: 42x24 track, inset thumb and embossed centre. */
export function Switch({ className, children, ...props }: Omit<SwitchProps, "children" | "className"> & {
  children?: ReactNode;
  className?: string;
}) {
  return (
    <AriaSwitch {...props} className={cx(styles.toggle, className)}>
      <span className={styles.track} aria-hidden="true">
        <span className={styles.thumb}><span className={styles.chip} /></span>
      </span>
      {children != null && <span>{children}</span>}
    </AriaSwitch>
  );
}

export function Tabs({ children, className, ...props }: Omit<TabsProps, "className" | "children"> & Block) {
  return <AriaTabs className={cx(styles.tabs, className)} {...props}>{children}</AriaTabs>;
}

export function TabList({ label, children, className }: Block & { label: string }) {
  return (
    <AriaTabList aria-label={label} className={cx(styles.tabList, className)}>
      {children}
    </AriaTabList>
  );
}

export function Tab({ id, children, icon: Icon, count, className }: Block & {
  id: string;
  icon: IconComponent;
  count?: number;
}) {
  return (
    <AriaTab id={id} className={cx(styles.tab, className)}>
      <Icon className={styles.icon} aria-hidden />
      <span>{children}</span>
      {count != null && <span aria-hidden="true" className={styles.count}>{count}</span>}
    </AriaTab>
  );
}

export function TabPanel({ className, ...props }: Omit<TabPanelProps, "className"> & { className?: string }) {
  return <AriaTabPanel {...props} className={cx(styles.panel, className)} />;
}
