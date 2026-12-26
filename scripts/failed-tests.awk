# Prints what matters of the output of a `cargo test` that failed: the suites that failed, without
# those that passed, and the names of the failed tests last.

function clip(line) { return length(line) > 1000 ? substr(line, 1, 1000) " ..." : line }

# Lines `from` to `to` of the suite. The panic comes after everything that the test printed, so
# leave out the middle of a long part, never the end.
function part(from, to,  i) {
  for (i = from; i <= to; i++) {
    if (to - from >= 100 && i == from + 20) {
      printf "... (%d lines left out)\n", to - from - 79
      i = to - 59
    }
    print clip(suite[i])
  }
}

function flush_suite(  i, from) {
  # The report starts at `failures:`. Without one the process died: show what it said last.
  if (!report) crashed++
  from = report ? report : 1
  for (i = from + 1; i <= n; i++) {
    if (suite[i] ~ /^---- .* ----$/) { part(from, i - 1); from = i }
  }
  part(from, n)
  n = report = listing = 0
  suites++
}

/^running [0-9]+ tests?$/ {
  if (running) flush_suite()
  n = 0
  running = 1
}
{ suite[++n] = $0 }
/^failures:$/ {
  # The first one starts the output of the tests, the last one their names.
  if (!report) report = n
  listing = 1
  next
}
listing && /^    [^ ]/ {
  name = substr($0, 5)
  if (!((suites, name) in seen)) { seen[suites, name]; names[++failed] = name }
  next
}
listing && NF { listing = 0 }
/^test result: ok\./ { n = report = running = 0 }
END {
  if (n) flush_suite()
  if (crashed) print "\nended without a report: it did not compile, crashed or was killed"
  if (failed) printf "\n%d failed:\n", failed
  for (i = 1; i <= failed; i++) {
    print "    " names[i]
    if (ENVIRON["GITHUB_ACTIONS"] == "true") print "::error title=Test failed::" names[i]
  }
}
