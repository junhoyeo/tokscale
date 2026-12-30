CREATE TABLE "user_previous_usernames" (
	"username_lower" varchar(39) PRIMARY KEY NOT NULL,
	"username" varchar(39) NOT NULL,
	"user_id" uuid NOT NULL,
	"changed_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "user_previous_usernames_lower_check" CHECK ("user_previous_usernames"."username_lower" = lower("user_previous_usernames"."username"))
);
--> statement-breakpoint
ALTER TABLE "user_previous_usernames" ADD CONSTRAINT "user_previous_usernames_user_id_users_id_fk" FOREIGN KEY ("user_id") REFERENCES "public"."users"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE INDEX "idx_user_previous_usernames_user_id" ON "user_previous_usernames" USING btree ("user_id");