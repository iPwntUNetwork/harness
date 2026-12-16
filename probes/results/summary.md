# Ollama endpoint probe results

- endpoint: remote Ollama host (redacted; set `PROBE_URL`)
- generated: 2026-12-15T12:17:08Z

| probe | http | seconds | note |
|---|---|---|---|
| get_api_version | 200 | 0.39 |  |
| get_api_ps | 200 | 0.28 |  |
| get_v1_models | 200 | 0.29 |  |
| show_mistral_7b | 200 | 0.27 |  |
| show_qwen3-coder_30b | 200 | 0.23 |  |
| openai_mistral_nostream | 200 | 4.23 |  |
| openai_mistral_stream | 200 | 0.44 |  |
| native_mistral_nostream | 200 | 0.54 |  |
| native_mistral_stream | 200 | 0.44 |  |
| mistral7b_openai_toolcall | 200 | 1.17 |  |
| mistral7b_openai_toolresult | 200 | 17.07 |  |
| mistral7b_native_toolcall | 200 | 1.1 |  |
| mistral7b_native_toolresult | 200 | 0.77 |  |
| openai_mistral_json_mode | 200 | 0.65 |  |
| native_mistral_json_mode | 200 | 0.55 |  |
| openai_qwen3_30b_think_default | 200 | 193.29 |  |
| native_qwen3_30b_think_default | 200 | 165.63 |  |
| native_qwen3_30b_think_off | 200 | 30.23 |  |
| openai_qwen3_30b_think_false_param | 200 | 36.29 |  |
| openai_qwen3_30b_reasoning_effort_none | 200 | 39.79 |  |
| qwen3coder_openai_toolcall | 200 | 114.13 |  |
| qwen3coder_openai_toolresult | 200 | 12.08 |  |
| qwen3coder_native_toolcall | 200 | 6.59 |  |
| qwen3coder_native_toolresult | 200 | 8.57 |  |
| err_openai_bad_model | 404 | 0.29 | http-error |
| err_native_bad_model | 404 | 0.22 | http-error |
| err_openai_tools_on_completion_only_model | 400 | 0.21 | http-error |
| auth_openai_bogus_bearer | 200 | 7.82 |  |
| auth_native_bogus_bearer | 200 | 0.47 |  |
