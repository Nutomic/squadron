// Squadron Lab fixture script — plain JS, self-hosted, no build step.
// Behavior: submitting the run form appends an entry to the runs list.
(function () {
  "use strict";

  function init() {
    var form = document.getElementById("run-form");
    var status = document.getElementById("form-status");
    var runsList = document.getElementById("runs-list");

    if (form === null || status === null || runsList === null) {
      return;
    }

    form.addEventListener("submit", function (event) {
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
