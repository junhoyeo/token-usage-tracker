CREATE TABLE "explore_snapshots" (
	"slot" text PRIMARY KEY NOT NULL,
	"version" text NOT NULL,
	"revision" bigint NOT NULL,
	"refreshed_at" timestamp with time zone NOT NULL,
	"payload" text NOT NULL
);
