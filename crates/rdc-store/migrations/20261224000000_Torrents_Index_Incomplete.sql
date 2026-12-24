CREATE INDEX "IX_Torrents_Incomplete" ON "Torrents" ("Type") WHERE "Completed" IS NULL;
