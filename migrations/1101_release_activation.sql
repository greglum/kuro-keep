-- First activation time. App origins serve `/_r/<release>/` only for releases activated at least
-- once and not retired; a validated release that was never activated is reachable only through
-- an operator preview.
ALTER TABLE releases ADD COLUMN activated_at timestamptz;
