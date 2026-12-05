SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

CREATE TABLE guardrail_policy_generation (
    id         bigint PRIMARY KEY CHECK (id = 1),
    generation bigint NOT NULL CHECK (generation >= 0)
);
INSERT INTO guardrail_policy_generation (id, generation) VALUES (1, 0);

-- A trigger versions direct SQL writes and app-delete cascades in the same transaction.
CREATE FUNCTION advance_guardrail_policy_generation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE guardrail_policy_generation SET generation = generation + 1 WHERE id = 1;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'guardrail policy generation row is missing';
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER guardrail_policy_generation_changed
AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON guardrail_policies
FOR EACH STATEMENT EXECUTE FUNCTION advance_guardrail_policy_generation();
