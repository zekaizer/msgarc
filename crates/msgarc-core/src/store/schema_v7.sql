-- How many `log` records of level `warn` the plugin of a run wrote. Only the count: the text stays in the plugin's log file.

ALTER TABLE job_runs ADD COLUMN warnings INTEGER NOT NULL DEFAULT 0;
