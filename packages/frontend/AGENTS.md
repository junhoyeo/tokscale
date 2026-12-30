# Frontend Guidelines

Paths and commands below are relative to `packages/frontend`. Check the referenced code before relying on these constraints.

## Database migrations

- After editing [the schema](./src/lib/db/schema.ts), run `bun run db:generate` (`drizzle-kit generate`). Commit the generated SQL and metadata together. Never assign indices or timestamps by hand in [the migration journal](./src/lib/db/migrations/meta/_journal.json).
- If two branches claim the same index, regenerate the unmerged migration against the updated base. Do not renumber files. Journal indices must be contiguous and `when` timestamps must strictly increase. Drizzle applies entries newer than the last applied timestamp, so an out-of-order migration can pass on an empty database but be skipped on an existing one.
- Never edit SQL that has already been applied, even to add comments. A change to the file alone does not rerun it. Put corrections in a new migration and explanatory notes in a separate Markdown file.
- Point `DATABASE_URL` at a disposable local PostgreSQL database and run `bun run test:migrations` to replay migrations and run the [consistency checks](./scripts/check-migrations.ts).

## Where the code runs

- Vercel functions run in the region set by `regions` in `vercel.json`. It must be the region of the production Postgres. A function elsewhere pays a cross-region round trip for every query, which turns a page that issues a few dozen queries into one that takes seconds. If the database moves, change both together.
- `src/lib/db/index.ts` sizes the connection pool per function instance. One instance serves many requests at once, so a pool of one makes every query wait behind the slowest one in flight. The total is instances times `max`, and the server's `max_connections` is the ceiling.

## Prerendered and per-request pages

- `isPrerenderedDeployment()` in `src/lib/prerender.ts` is true on Vercel. There the root layout does not call `connection()`, so a page that reads no cookies, headers or search params is built at deploy time and served from the CDN. A self-hosted build prerenders nothing, because `APP_URL` is only known when the container starts.
- A prerendered page is never refreshed unless it exports `revalidate`. Any such page that reads the database must export it.
- After adding a page or a data source, read the route table of a Vercel-like build: `VERCEL=1 DATABASE_URL=<local> bunx next build`. Rows marked `○` or `●` are prerendered and need the right `Revalidate` value; rows marked `ƒ` render per request. A page that shows anything about the signed-in user must be `ƒ` or load that part in the browser.
- A prerendered page is published as a whole and kept until the next rebuild. Let a failed load throw there, as `section()` in `src/app/(main)/page.tsx` does, so the last complete page stays up. Catching the error publishes an empty section instead.
- Hiding or deleting public usage must reach prerendered pages at once. A page carries the cache tags of the data it reads, so `expireExploreCache()` already covers pages built from the explore rollups. A page that reads usage through an untagged path would stay stale: tag it or call `revalidatePath`.

## Hidden clients and models

- `users.hidden_usage` is display only: a hidden client or model is not named on public pages, while totals, ranks and the stored rows keep it. A new public page that lists a user's clients or models by name must filter them: `filterSourceBreakdown` in `src/lib/hiddenUsage/index.ts` for JSON read in code, the predicates in `src/lib/hiddenUsage/sql.ts` for cells expanded in SQL.
- Do not subtract hidden usage from totals in cross-user queries. Expanding every hider's JSON there pushes the plan past `jit_above_cost`, and JIT compilation costs more than the query itself.

## Links, metadata and images

- `generateMetadata` runs for link prefetches as well as page views. Keep it to cached reads such as `getModelSummary`; never run a usage scan there.
- Links to `/u/<username>` and `/models/<key>` pass `prefetch={false}`. Those pages render per request and have no loading state, so a prefetch fetches no content and only invokes the function, once per visible row of every list.
- Build avatar URLs with `avatarSrc` or `sizedAvatarUrl` from `src/lib/avatar.ts`. A stored GitHub avatar URL has no size, and GitHub then returns the full image for a slot of a few dozen pixels.
