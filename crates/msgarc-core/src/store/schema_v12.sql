-- The runs of one stage and source in the order of their row ids, which `last_runs` reads from the
-- latest.

CREATE INDEX job_runs_last ON job_runs (stage, source_id);
