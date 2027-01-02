-- Deliberately independent of Torrents: a media manager may remove the source immediately.
CREATE TABLE "SeedJobs" (
    "JobId" TEXT NOT NULL CONSTRAINT "PK_SeedJobs" PRIMARY KEY,
    "Hash" TEXT NOT NULL,
    "IsFile" INTEGER NOT NULL,
    "Content" TEXT NOT NULL
);
