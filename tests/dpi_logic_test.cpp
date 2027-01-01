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
    // Fake-cursor erase snap: cell x=77 w=8 at 150% has right
    // edge 85*1.5=127.5 physical (half pixel -> residue line);
    // snapped right must be 128/1.5, left 115/1.5 (77*1.5=115.5
    // floors to 115). At 100% the rect is unchanged.
    RectF s = snapOutward({77, 10, 8, 20}, 1.5);
    assert(std::fabs(s.x - 115 / 1.5) < 1e-9);
    assert(std::fabs(s.x + s.w - 128 / 1.5) < 1e-9);
    assert(std::fabs(s.y - 15 / 1.5) < 1e-9);
    assert(std::fabs(s.y + s.h - 45 / 1.5) < 1e-9);
    RectF s1 = snapOutward({77, 10, 8, 20}, 1.0);
    assert(s1.x == 77 && s1.y == 10 && s1.w == 8 && s1.h == 20);
    std::cout << "dpi_logic ok\n";
}
