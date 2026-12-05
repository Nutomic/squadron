-- Squadron Lab local lanes: each lane works in its own copy of the target
-- folder under $SQUADRON_DATA/runs/<run_id>/lanes/<n>/. The DB stores the
-- copy's path (replaces the sprite-side workdir bookkeeping).
ALTER TABLE lanes ADD COLUMN local_path TEXT;
