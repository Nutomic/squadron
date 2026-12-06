document.addEventListener('click', function (e) {
  var chip = e.target.closest('[data-brief]');
  if (chip) {
    var ta = document.querySelector('#brief');
    if (ta) ta.value = chip.getAttribute('data-brief');
    return;
  }
  // Decision 9: run cards are plain <a href> elements — no row-click wiring
  // needed (the old runs-table tr[data-run-link] handler is gone with it).
});
