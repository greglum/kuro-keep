-- Round 5b search stores: Weaviate, Milvus and Pinecone (HTTP) and Redis (RESP over TCP) join the
-- vector stores reached through a search connection. Presets stay unconstrained text; the API
-- validates them against their protocol.

ALTER TABLE connections DROP CONSTRAINT connections_protocol_check;
ALTER TABLE connections ADD CONSTRAINT connections_protocol_check
    CHECK (protocol IN ('openai_compatible', 'bedrock', 'anthropic', 'gemini', 'cohere',
                        'qdrant', 'opensearch', 'elasticsearch', 'chroma',
                        'weaviate', 'milvus', 'pinecone', 'redis'));
