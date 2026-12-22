import { Navigation } from "@/components/layout/Navigation";
import { PublicFooter } from "@/components/layout/PublicFooter";
import styles from "./CapitalShell.module.css";

/** Page frame for the capital section: the navy night of the home page. */
export function CapitalShell({ children }: { children: React.ReactNode }) {
  return (
    <div className={`service-page-shell ${styles.shell}`}>
      <Navigation />
      <main className={styles.main} id="main-content">
        {children}
      </main>
      <PublicFooter />
    </div>
  );
}
