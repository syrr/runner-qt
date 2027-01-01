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

// Snap a logical rect outward to physical-pixel boundaries.
// Erasing an app-drawn (inverse) fake-cursor cell that was
// baked into the frame cache: at 150% the integer logical
// cell edge lands on a half physical pixel, so the inverse
// fill and the erase fill each cover that edge column only
// partially and the double blend leaves a 1px dark residue
// line beside the bar cursor (boss 2027-01-01, pi input,
// appears probabilistically while moving the cursor -- only
// columns whose edge is fractional). Filling the snapped
// rect covers the edge column fully.
struct RectF { double x, y, w, h; };
inline RectF snapOutward(RectF r, double dpr) {
    if (dpr <= 0) dpr = 1.0;
    const double left = std::floor(r.x * dpr) / dpr;
    const double top = std::floor(r.y * dpr) / dpr;
    const double right = std::ceil((r.x + r.w) * dpr) / dpr;
    const double bottom = std::ceil((r.y + r.h) * dpr) / dpr;
    return {left, top, right - left, bottom - top};
}

} // namespace dpi_logic
