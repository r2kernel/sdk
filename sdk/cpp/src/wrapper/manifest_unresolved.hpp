#pragma once

// Interfaces of deployed subsystems whose public contract this process does
// not know (Python UNRESOLVED_VISIBILITY, _reject_unresolved). The deployment
// loader sets the visibility; no manifest can declare it. Kept in the existing
// field so that the public structs keep their 1.x layout.

#include "r2kernel/wrapper/manifest.hpp"

#include <string>

namespace r2kernel::wrapper {

inline constexpr const char* kUnresolvedVisibility = "unresolved";

inline bool is_unresolved(const InterfaceDeclaration& declaration) {
    return declaration.visibility == kUnresolvedVisibility;
}

inline ManifestError unknown_public_contract(const std::string& field, const std::string& contract) {
    return ManifestError(field + " uses unknown public contract '" + contract
                         + "'; public subsystem interfaces must reference a R2Kernel spec contract "
                           "(component.* or api.*). Use visibility: internal for private/tutorial wiring.");
}

inline void reject_unresolved(const InterfaceDeclaration& declaration, const std::string& field) {
    if (is_unresolved(declaration)) throw unknown_public_contract(field, declaration.contract);
}

}  // namespace r2kernel::wrapper
