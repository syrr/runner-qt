#include "../app/cwd_logic.h"
#include <cassert>
#include <iostream>
int main() {
    using namespace cwd_logic;
    assert(decodeReportedPwd("file:///home/me/code") ==
           "/home/me/code");
    assert(decodeReportedPwd("file://linux-box/home/me/my%20proj") ==
           "/home/me/my proj");
    assert(decodeReportedPwd("file:///C:/Users/me/code") ==
           "C:\\Users\\me\\code");
    assert(decodeReportedPwd("D:\\work\\proj") == "D:\\work\\proj");
    assert(decodeReportedPwd("/srv/app") == "/srv/app");
    assert(decodeReportedPwd("").empty());
    assert(choose("file:///tmp/x", "/overview") == "/tmp/x");
    assert(choose("", "/overview") == "/overview");
    assert(choose("", "").empty());
    std::cout << "cwd_logic ok\n";
}
