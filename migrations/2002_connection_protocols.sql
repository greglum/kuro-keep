-- Round 2 model protocols: Anthropic Messages, Gemini (Gemini API and Vertex AI presets) and
-- Cohere v2 join the OpenAI-compatible protocol and Bedrock. Presets stay unconstrained text;
-- the API validates them against their protocol.

ALTER TABLE connections DROP CONSTRAINT connections_protocol_check;
ALTER TABLE connections ADD CONSTRAINT connections_protocol_check
    CHECK (protocol IN ('openai_compatible', 'bedrock', 'anthropic', 'gemini', 'cohere'));
