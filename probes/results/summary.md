# Ollama endpoint probe results

- endpoint: `https://ruths-mac-studio-1.tailbc8eba.ts.net`
- generated: 2026-12-15T04:29:10Z

| probe | http | seconds | note |
|---|---|---|---|
| get_api_version | 200 | 0.47 |  |
| get_api_ps | 200 | 0.33 |  |
| get_v1_models | 200 | 0.39 |  |
| show_mistral_7b | 200 | 0.49 |  |
| show_qwen3-coder_30b | 200 | 0.43 |  |
| openai_mistral_nostream | 200 | 5.27 |  |
| openai_mistral_stream | 200 | 0.58 |  |
| native_mistral_nostream | 200 | 0.58 |  |
| native_mistral_stream | 200 | 0.56 |  |
| mistral7b_openai_toolcall | 200 | 1.21 |  |
| mistral7b_openai_toolresult | 200 | 1.14 |  |
| mistral7b_native_toolcall | 200 | 0.94 |  |
| mistral7b_native_toolresult | 200 | 0.89 |  |
| openai_mistral_json_mode | 200 | 0.74 |  |
| native_mistral_json_mode | 200 | 0.71 |  |
| openai_qwen3_30b_think_default | 200 | 183.37 |  |
| native_qwen3_30b_think_default | 200 | 47.9 |  |
| native_qwen3_30b_think_off | 200 | 17.72 |  |
| openai_qwen3_30b_think_false_param | 200 | 22.09 |  |
| openai_qwen3_30b_reasoning_effort_none | 200 | 29.24 |  |
| qwen3coder_openai_toolcall | 200 | 105.89 |  |
| qwen3coder_openai_toolresult | 200 | 13.59 |  |
| qwen3coder_native_toolcall | 200 | 7.15 |  |
| qwen3coder_native_toolresult | 200 | 9.3 |  |
| err_openai_bad_model | 404 | 0.39 | http-error |
| err_native_bad_model | 404 | 0.37 | http-error |
| err_openai_tools_on_completion_only_model | 400 | 0.38 | http-error |
| auth_openai_bogus_bearer | 200 | 7.49 |  |
| auth_native_bogus_bearer | 200 | 0.58 |  |
