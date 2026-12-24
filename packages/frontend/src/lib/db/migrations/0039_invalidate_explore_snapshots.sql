-- Cover every writer, including older deployments that still advance the revision.
CREATE FUNCTION public.clear_explore_snapshots() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  DELETE FROM public.explore_snapshots;
  RETURN NEW;
END;
$$;
--> statement-breakpoint
CREATE TRIGGER clear_explore_snapshots
AFTER UPDATE OF revision ON public.explore_cache_revision
FOR EACH ROW WHEN (OLD.revision IS DISTINCT FROM NEW.revision)
EXECUTE FUNCTION public.clear_explore_snapshots();
