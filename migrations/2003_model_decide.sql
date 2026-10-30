-- Round 2 decision models: `model.decide` joins the operations that grants and the paid-operation
-- ledger accept. A decision is a paid model call, settled like generate.

ALTER TABLE app_resource_grants DROP CONSTRAINT app_resource_grants_operation_check;
ALTER TABLE app_resource_grants ADD CONSTRAINT app_resource_grants_operation_check
    CHECK (operation IN ('sql.query', 'vector.search', 'model.generate', 'model.embed', 'model.decide'));

ALTER TABLE user_resource_grants DROP CONSTRAINT user_resource_grants_operation_check;
ALTER TABLE user_resource_grants ADD CONSTRAINT user_resource_grants_operation_check
    CHECK (operation IN ('sql.query', 'vector.search', 'model.generate', 'model.embed', 'model.decide'));

ALTER TABLE paid_operations DROP CONSTRAINT paid_operations_operation_check;
ALTER TABLE paid_operations ADD CONSTRAINT paid_operations_operation_check
    CHECK (operation IN ('model.generate', 'model.embed', 'model.decide'));
