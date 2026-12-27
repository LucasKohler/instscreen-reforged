# Referências das telas

Cada pasta guarda o protótipo de uma tela: `screen.png` (imagem) e `code.html`. A `ficha.md`, quando existe, traz as medidas e as decisões do Lucas para refazer a tela no app. A versão que vale é a v2, do [projeto Neon Arena v2 no Stitch](https://stitch.withgoogle.com/projects/1831152515243208225), 1440 × 1024. `NN` é o número da tela na v2 e o nome da captura do app, `target/telas/NN.png`.

| NN | Pasta | Versão salva | Tamanho |
| :--- | :--- | :--- | :--- |
| 01 | `1.1_in_cio_copiar_link` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 02 | `1.2_escolher_tela_webcam` | **v1, falta a v2** | 2560 × 2048 |
| 03 | `1.3_transmitindo_ao_vivo` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 04 | `3.3_configura_es` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 05 | `2.1_aguardando` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 06 | `2.2_conectando` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 07 | `3.1_erro_de_conex_o` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 08 | `3.2_pc_fraco_ltimo_recurso` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 09 | `2.3_assistindo_1_pessoa` | v2, baixada em 23/12/2026 | 1440 × 1024 |
| 10 | `2.4_v_rias_transmiss_es_at_4` | **v1, falta a v2** | 1600 × 1280 |
| 11 | `2.5_webcam_ampliada` | **v1, falta a v2** | 1600 × 1280 |
| 12 | `2.6_udio_e_qualidade` | **v1, falta a v2** | 1600 × 1280 |

- Não use as telas marcadas como v1 para comparar com o app: baixe a v2 antes.
- No `code.html` das telas 03, 08 e 09, as fotos embutidas em base64 viraram `screen.png#foto-embutida-removida`, para o arquivo caber na leitura de um agente. O resto do HTML é o original.
- Captura do app: `cargo test telas_png -- --ignored`. Só a tela 03 já usa os mesmos dados do protótipo; confira os das outras antes de comparar.
