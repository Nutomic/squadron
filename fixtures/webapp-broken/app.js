// Squadron Lab BROKEN fixture script — the bug the lab is meant to fix.
// Deliberate defect: the script looks up "submt-btn" while the markup ids the
// button "submit-btn", so `button` is null and addEventListener throws
// TypeError: null is not an object. The Queue run button does nothing and the
// console shows an uncaught error on every load.
(function () {
  "use strict";

  function init() {
    var form = document.getElementById("run-form");
    var status = document.getElementById("form-status");
    var runsList = document.getElementById("runs-list");
    var button = document.getElementById("submt-btn");

    if (form === null || status === null || runsList === null) {
      return;
    }

    button.addEventListener("submit", function (event) {
      event.preventDefault();
      var goalInput = document.getElementById("run-goal");
      var goal = goalInput && goalInput.value ? goalInput.value.trim() : "";
      if (goal === "") {
        status.textContent = "Enter a goal first.";
        return;
      }
      var item = document.createElement("li");
      item.textContent = "queued — " + goal;
      runsList.appendChild(item);
      status.textContent = "Run queued.";
      form.reset();
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
