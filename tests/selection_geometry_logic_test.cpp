#include "../app/selection_geometry_logic.h"
#include <cassert>
#include <cmath>
#include <iostream>
int main() {
    using namespace selection_geometry_logic;
    auto near = [](double a, double b) { return std::abs(a - b) < 1e-9; };
    // Sarasa-like fractional advance, integer geometry width.
    const double cellWf = 7.33, cellW = 7;
    for (double pad : {0.0, 6.0}) { // agent / shell padding
        for (int col : {0, 1, 5, 40, 100, 160}) {
            for (double frac : {0.0, 0.25, 0.5, 0.59, 0.61, 0.99}) {
                double x = pad + (col + frac) * cellWf;
                double syn = syntheticX(x, pad, cellWf, cellW);
                // Library derives column and within-cell fraction
                // from (synthetic - pad) / cellW: both preserved.
                assert(int((syn - pad) / cellW) == col);
                assert(near(libraryFrac(syn, pad, cellW), frac));
            }
        }
    }
    // Regression: raw x at col 100 centre gave library frac far
    // from 0.5 (phase drift), flipping the 60% inclusion
    // threshold; synthetic keeps it at 0.5.
    double raw = 100.5 * cellWf;
    assert(std::abs(libraryFrac(raw, 0, cellW) - 0.5) > 0.2);
    assert(near(libraryFrac(syntheticX(raw, 0, cellWf, cellW), 0, cellW),
                0.5));
    // Degenerate widths pass x through.
    assert(syntheticX(42, 6, 0, 7) == 42);
    std::cout << "selection_geometry_logic ok\n";
}
