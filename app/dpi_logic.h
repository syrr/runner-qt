#pragma once
// DPI-change refresh decision (boss 2026-12-29): returning
// from a 200% remote session left notification/UI font
// enlarged at the old scale. Any real DPR change must
// re-resolve fonts/metrics; identical reports (Qt sends
// several during a display switch) must not churn.
#include <cmath>

namespace dpi_logic {

inline bool changed(double oldDpr, double newDpr) {
    if (newDpr <= 0) return false;
    if (oldDpr <= 0) return true;
    return std::fabs(oldDpr - newDpr) > 0.01;
}

// WM_NCHITTEST lParam and GetWindowRect are physical pixels;
// Qt widget geometry is logical. At 150% the unconverted point
// is 1.5x too far from the window origin: the right resize
// zone fired at ~66% width and the caption band was missed
// (boss 2027-01-01, 2880x1880 @150%). Convert via the physical
// window origin so secondary-monitor offsets stay correct.
struct Point { int x; int y; };
inline Point logicalLocalPoint(Point physical, Point windowTopLeftPhysical,
                               double dpr) {
    if (dpr <= 0) dpr = 1.0;
    return {static_cast<int>(std::lround((physical.x - windowTopLeftPhysical.x) / dpr)),
            static_cast<int>(std::lround((physical.y - windowTopLeftPhysical.y) / dpr))};
}

} // namespace dpi_logic
