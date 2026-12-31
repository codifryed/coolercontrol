// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef ADDRESSWIZARD_H
#define ADDRESSWIZARD_H

#include <QCheckBox>
#include <QComboBox>
#include <QLabel>
#include <QLineEdit>
#include <QList>
#include <QPushButton>
#include <QSettings>
#include <QWizardPage>

#include "connections.h"

class IntroPage final : public QWizardPage {
  Q_OBJECT

 public:
  explicit IntroPage(QWidget* parent = nullptr);

  /// An empty detail hides the error line.
  void setError(const QString& detail) const;

 private:
  QLabel* m_leadLabel;
  QLabel* m_label;
  QLabel* m_errorLabel;
};

class AddressPage final : public QWizardPage {
  Q_OBJECT

 public:
  explicit AddressPage(QWidget* parent = nullptr);

  /// The page is built once with the window, so without this it shows whatever was
  /// configured at startup rather than what is configured now.
  void reload() const;

  /// Returns the connection that should now be live. Editing an entry's address edits
  /// that entry rather than adding a second one.
  [[nodiscard]] connections::Connection commit() const;

  void resetAddressInputValues() const;

  void forgetTrustedCertificates() const;

  void refreshForgetCertsButton() const;

  /// Same as IntroPage's: the wizard reopens on whichever page was last shown, so the
  /// reason has to be on both or it is invisible exactly when it matters.
  void setError(const QString& detail) const;

 private:
  QLabel* m_errorLabel;
  // Selecting a row does not switch to it: Apply does, so the error-recovery flow keeps
  // its single confirm step.
  QComboBox* m_savedCombo;
  QPushButton* m_removeButton;
  QLineEdit* m_nameLineEdit;
  QLineEdit* m_addressLineEdit;
  QLineEdit* m_portLineEdit;
  QCheckBox* m_sslCheckbox;
  QCheckBox* m_strictTlsCheckbox;
  QPushButton* m_defaultButton;
  QPushButton* m_forgetCertsButton;

  mutable bool m_populating{false};

  void showConnection(const connections::Connection& connection) const;

  [[nodiscard]] connections::Connection editedConnection() const;

  void refreshRemoveButton() const;
};
#endif  // ADDRESSWIZARD_H
