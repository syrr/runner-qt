#pragma once
// Mouse -> libghostty geometry normalization (boss 2026-12-26:
// drag selection offset by a cell).
//
// Painting and cellAt() use the exact fractional cell width
// (Sarasa advance ~7.33px) plus shell left padding, but the
// libghostty selection-gesture and mouse-encoder geometry APIs
// take an *integer* cell_width. Feeding them the raw widget x
// with cell_width = round(cellWf) makes the library compute
// (x - padding) % cell_width for its 60%-of-cell inclusion
// threshold: the modulo phase drifts by (cellWf - cellW) per
// column, so at larger columns the threshold decision is
// effectively random and selection ends land a cell off from
// the glyph under the cursor. The gesture geometry also had
// padding_left hard-coded 0 while shell panes paint with 6px
// padding, shifting the phase by almost a whole cell there.
//
// Fix: rescale x into the library's integer-cell space so the
// column and the within-cell fraction are preserved exactly:
//   synthetic = pad + (x - pad) / cellWf * cellW
// Then (synthetic - pad) % cellW == frac * cellW at every
// column, and geometry padding_left must be the real pad.
namespace selection_geometry_logic {

inline double syntheticX(double x, double pad, double cellWf,
                         double cellW) {
    if (cellWf <= 0 || cellW <= 0) return x;
    return pad + (x - pad) / cellWf * cellW;
}

// Within-cell fraction the library will derive from a synthetic
// x: ((synthetic - pad) mod cellW) / cellW, in [0, 1).
inline double libraryFrac(double synthetic, double pad, double cellW) {
    if (cellW <= 0) return 0;
    double v = (synthetic - pad) / cellW;
    long long whole = static_cast<long long>(v);
    if (v < whole) --whole; // floor for negatives
    return v - double(whole);
}

} // namespace selection_geometry_logic
