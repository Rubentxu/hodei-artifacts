HSP-399 - [HSP-246] guarda del contrato de reachability actualizada a su frase traducida
========================================================================================

Fecha: 2026-12-06. Worker: HSP-399. Base: origin/main = 6940c61
(6940c61d7b25a8a7e4abfd174900961caba8ceb7). Rama:
fix/hsp-399-reachability-contract-phrase. Sin push, sin PR, sin merge,
sin escritura en el backlog.

Decision: ACTUALIZAR LA GUARDA (opción b del brief), no restaurar la
frase española.

Por qué
-------
- La frase «no presupone ningun analizador» fue eliminada de forma
  deliberada por la iniciativa HSP-246 de traducción de comentarios a
  inglés: el encabezado de src/lib.rs pasó de
  `# El contrato no presupone ningun analizador` a
  `# The contract presupposes no analyser` en 2460c82 (parte 1);
  66854e9 (parte 3) tradujo el test sin actualizar la guarda.
- Restaurar la frase española reintroduciría un comentario en español
  en código, contra la decisión vigente de HSP-246 y contra la regla
  «código y comentarios en inglés».
- El objeto de la guarda sigue existiendo y dice lo mismo: el
  enunciado del contrato («el contrato no presupone ningún analizador»)
  está escrito donde vive el código, traducido literalmente. Solo cambió
  el idioma; la guarda debe mirar la frase vigente.

Equivalencia demostrada
-----------------------
- `git show 21a19e1:crates/hodei-reachability/src/lib.rs` (línea 23):
  `//! # El contrato no presupone ningun analizador` (frase que la
  guarda original protegía, junto al cuerpo «The contract does not
  mention any analyser», ya en inglés desde el origen).
- `git show 2460c82^:crates/hodei-reachability/src/lib.rs` (línea 23):
  mismo encabezado español justo antes de la traducción; el diff de
  2460c82 lo convierte en `//! # The contract presupposes no analyser`.
- El cuerpo de la sección no cambió de sentido: «The contract does not
  mention any analyser. It says what an evidence has to carry...» está
  idéntico antes y después de las dos traducciones.
- La guarda nueva mira exactamente el encabezado vigente:
  `source.contains("The contract presupposes no analyser")`.

Commits de la ronda
-------------------
- 797cff6  fix(hsp399): la guarda del contrato mira su frase ya
  traducida (HSP-246) — 1 fichero, +4/-2:
  crates/hodei-reachability/tests/reachability_contract.rs
- (este fichero de evidencia, commit aparte)

Batería de comandos y resultados literales
------------------------------------------

ROJO en la base (árbol limpio, SHA 6940c61), reproducido por el worker
(y coincidente con el ROJO del supervisor citado en el brief):

    $ cargo test -p hodei-reachability
    test the_contract_carries_its_coverage_and_its_limits ... FAILED
    thread '...' panicked at crates/hodei-reachability/tests/reachability_contract.rs:82:5:
    the contract says that it does not presuppose an analyser
    test result: FAILED. 5 passed; 1 failed; 0 ignored; 0 measured

VERDE en 797cff6 (post-fix):

    $ cargo test -p hodei-reachability
      Running unittests src/lib.rs ... test result: ok. 9 passed; 0 failed
      Running tests/reachability_contract.rs ... test result: ok. 6 passed; 0 failed
      Doc-tests hodei_reachability ... test result: ok. 0 passed; 0 failed

    $ cargo fmt -p hodei-reachability -- --check
    FMT_OK (sin diferencias)

    $ cargo clippy -p hodei-reachability --all-targets
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 7.64s
    (sin advertencias)

    $ cargo test --test ci_suites
    running 11 tests
    ... 11 passed ...
    test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured

    $ cargo test --test hsp243_user_guides
    running 7 tests
    ... 7 passed ...
    test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured

Límites: lo que NO se afirma
----------------------------
- No se afirma que main esté verde en su totalidad: solo se afirma que
  hodei-reachability completo, ci_suites (11) y hsp243_user_guides (7)
  están en verde sobre 797cff6, junto a fmt y clippy del crate.
- No se afirma que «The contract presupposes no analyser» sea la mejor
  redacción posible en inglés (es una calco del español); se afirma solo
  que es la frase vigente escrita en la fuente y que la guarda apunta a
  ella.
- No se tocó src/lib.rs, ningún otro test, ni el radio del contrato
  (AC #3). El diff total de la ronda es 1 fichero de test, +4/-2.
- No se ejecutó ningún carril de Dgraph ni contenedores (el radio del
  brief no lo exige; hsp243_user_guides corre sin Dgraph).
- No se verificaron otras suites de pipeline.kts fuera de las exigidas
  por la verificación proporcional del brief.
- El acierto de clippy mostrado es del crate hodei-reachability
  únicamente (--all-targets sobre -p hodei-reachability).
