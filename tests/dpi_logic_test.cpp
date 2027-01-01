#include "../app/dpi_logic.h"
#include <cassert>
#include <iostream>
int main() {
    using namespace dpi_logic;
    assert(changed(2.0, 1.0));   // remote 200% -> local 100%
    assert(changed(1.0, 2.0));
    assert(changed(1.25, 1.5));
    assert(!changed(1.0, 1.0));
    assert(!changed(2.0, 2.005));
    assert(changed(0, 1.0));
    assert(!changed(1.0, 0));
    // 150%: physical point at logical (1000,20) in a window at
    // physical (300,150) is (300+1500,150+30); must map back.
    Point p = logicalLocalPoint({1800, 180}, {300, 150}, 1.5);
    assert(p.x == 1000 && p.y == 20);
    // Right edge of a 1200-logical-wide window: physical offset
    // 1790 -> logical 1193 (inside 8px resize zone), while 60%
    // width (physical offset 1080 -> logical 720) must not.
    assert(logicalLocalPoint({1790, 0}, {0, 0}, 1.5).x == 1193);
    assert(logicalLocalPoint({1080, 0}, {0, 0}, 1.5).x == 720);
    // 100% and invalid DPR pass through.
    assert(logicalLocalPoint({50, 60}, {10, 10}, 1.0).x == 40);
    assert(logicalLocalPoint({50, 60}, {10, 10}, 0).y == 50);
    std::cout << "dpi_logic ok\n";
}
