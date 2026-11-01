-- Round 5c managed retrieval: Azure AI Search, Amazon Bedrock Knowledge Bases and Vertex AI Search
-- join the search connections (`search.query` only). The service ranks and owns its index; the
-- middleware sends the query text. A managed search is a paid operation: it reserves the resource's
-- per-query price against the app's allowance and settles it like a model call, so
-- `search.query` joins the operations the paid-operation ledger accepts.

ALTER TABLE connections DROP CONSTRAINT connections_protocol_check;
ALTER TABLE connections ADD CONSTRAINT connections_protocol_check
    CHECK (protocol IN ('openai_compatible', 'bedrock', 'anthropic', 'gemini', 'cohere',
                        'qdrant', 'opensearch', 'elasticsearch', 'chroma',
                        'weaviate', 'milvus', 'pinecone', 'redis',
                        'azure_ai_search', 'bedrock_kb', 'vertex_ai_search'));

ALTER TABLE paid_operations DROP CONSTRAINT paid_operations_operation_check;
ALTER TABLE paid_operations ADD CONSTRAINT paid_operations_operation_check
    CHECK (operation IN ('model.generate', 'model.embed', 'model.decide', 'search.query'));
