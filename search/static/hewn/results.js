// SearXNG's filter changes submit the form directly, bypassing the submit
// handler that normally copies the selected category buttons into the query.
const categories = document.querySelector("#selected-categories");
if (categories) {
  categories.form.addEventListener("formdata", event => {
    const selected = document.querySelectorAll("#categories_container button.selected");
    const names = Array.from(selected, button => button.name.slice("category_".length));
    event.formData.set(categories.name, names.join(","));
  });
}

const compact = matchMedia("(max-width: 52rem)");
const toggle = document.querySelector("#hewn-filters-toggle");
const filters = document.querySelector("#hewn-filters");

function setFiltersVisible(visible) {
  toggle.setAttribute("aria-expanded", String(visible));
  filters.hidden = !visible;
}

function layoutFilters() {
  toggle.hidden = !compact.matches;
  setFiltersVisible(!compact.matches);
}

layoutFilters();
compact.addEventListener("change", layoutFilters);
toggle.addEventListener("click", () => setFiltersVisible(filters.hidden));

if (compact.matches) {
  const info = document.querySelector("#infoboxes details");
  if (info) info.open = false;
  const active = document.querySelector("#categories_container :is(.selected, input:checked + label)");
  active?.scrollIntoView({block: "nearest", inline: "nearest"});
}
